//! Main window: header bar with breadcrumb and sort menu, folder tree,
//! thumbnail grid and status bar.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};

use crate::accent::{self, Accent};
use crate::cache;
use crate::grid::{self, Grid};
use crate::loader::Thumbnailer;
use crate::media::Kind;
use crate::model::{self, FileItem, Show, SortKey};
use crate::prefs::{self, Startup};
use crate::scan::{self, ScanMsg};
use crate::settings::Settings;
use crate::storage;
use crate::trace;
use crate::tree::FolderTree;
use crate::viewer::{SlideshowOptions, Viewer};
use crate::watch::FolderWatch;

mod files;
mod fullscreen;
mod properties;
mod transfer;

pub struct Window {
    window: adw::ApplicationWindow,
    paned: gtk::Paned,
    /// Back/forward buttons above the folder tree.
    pane: gtk::Box,
    /// Back/forward buttons at the left of the header bar.
    nav: gtk::Box,
    /// Folders visited, and where we are in them (back/forward).
    history: RefCell<(Vec<PathBuf>, usize)>,
    walking: Cell<bool>,
    tree: Rc<FolderTree>,
    grid: Grid,
    thumbnailer: Rc<Thumbnailer>,
    stack: gtk::Stack,
    empty: adw::StatusPage,
    store: gio::ListStore,
    selection: gtk::MultiSelection,
    sorter: gtk::CustomSorter,
    sort: Rc<Cell<(SortKey, bool)>>,
    /// The shuffle seed while this folder is shuffled.
    shuffle: Rc<Cell<Option<u64>>>,
    sort_label: gtk::Label,
    sort_icon: gtk::Image,
    /// Which files show (folders always do).
    show: Rc<Cell<Show>>,
    filter: gtk::CustomFilter,
    search: Rc<RefCell<String>>,
    search_entry: gtk::SearchEntry,
    show_label: gtk::Label,
    show_icon: gtk::Image,
    /// Sits before the Show button, as wide as the folder pane.
    show_spacer: gtk::Box,
    crumbs: gtk::Box,
    count_label: gtk::Label,
    selection_label: gtk::Label,
    size: gtk::Adjustment,
    pane_width: Cell<i32>,
    show_hidden: Cell<bool>,
    /// The search box also looks in subfolders.
    search_subfolders: Cell<bool>,
    /// The running subfolder search (debounce, then walk), and whether it is still going.
    sub_task: RefCell<Option<glib::JoinHandle<()>>>,
    sub_running: Cell<bool>,
    /// True while adding/removing subfolder-search rows in `store`, so they
    /// don't mark the open folder's saved listing dirty.
    sub_updating: Cell<bool>,
    startup_folder: Rc<RefCell<Startup>>,
    current: RefCell<Option<PathBuf>>,
    scan_task: RefCell<Option<glib::JoinHandle<()>>>,
    /// Item count and total bytes of the current folder, per kind (`Kind as usize`).
    totals: Cell<[(u32, u64); 4]>,
    scanning: Cell<bool>,
    /// True until the first folder finishes loading (falls back to Home if it fails).
    startup: Cell<bool>,
    /// A live re-sort is scheduled (metadata arriving while sorting by it).
    resort_queued: Cell<bool>,
    /// Holds the paned and status bar; context menus are parented here.
    content: gtk::Box,
    toasts: adw::ToastOverlay,
    /// What we last put on the clipboard: (paths, cut).
    clipboard: RefCell<Option<(Vec<PathBuf>, bool)>>,
    viewer: Rc<Viewer>,
    /// The fullscreen viewer's own window (see `open_viewer`), kept hidden
    /// between visits, and its toasts (Trash with Undo while viewing).
    viewer_window: adw::Window,
    viewer_toasts: adw::ToastOverlay,
    viewer_black: Rc<Cell<bool>>,
    volume: Cell<f64>,
    loop_videos: Cell<bool>,
    accent: Cell<Accent>,
    slideshow: Cell<SlideshowOptions>,
    /// A file opened from outside, shown once the folder scan lists it.
    pending_open: RefCell<Option<PathBuf>>,
    /// Watches the open folder for changes made by other apps.
    watch: RefCell<Option<FolderWatch>>,
    /// Paths the watch reported, to be checked once no scan or file
    /// operation is running (those update the grid themselves) and the last
    /// check is done.
    changed: RefCell<HashSet<PathBuf>>,
    checking: Cell<bool>,
    /// A check is scheduled for paths that had to wait for the viewer's edits.
    recheck_queued: Cell<bool>,
    /// File operations running.
    ops_running: Cell<u32>,
    /// Copies, moves and deletions in progress, in the status bar.
    transfers: Rc<transfer::Transfers>,
    /// Asked to quit once the running transfers are cancelled.
    quitting: Cell<bool>,
    /// The scanned folder whose listing the grid holds, and whether it has
    /// hidden files; `None` until its scan is done (or if it failed).
    listed: RefCell<Option<(PathBuf, bool)>>,
    /// The grid differs from the folder's saved listing.
    listing_dirty: Cell<bool>,
}

impl Window {
    /// Opens `initial` (a file or folder from outside) instead of the start folder.
    pub fn new(app: &adw::Application, settings: Settings, initial: Option<PathBuf>) -> Rc<Self> {
        accent::apply(settings.accent);
        let sort = Rc::new(Cell::new((settings.sort_key, settings.sort_ascending)));
        let store = gio::ListStore::new::<FileItem>();
        let shuffle = Rc::new(Cell::new(None));
        let sorter = model::sorter(sort.clone(), shuffle.clone());
        let show = Rc::new(Cell::new(settings.show));
        let search = Rc::new(RefCell::new(String::new()));
        let filter = model::filter(show.clone(), search.clone());
        let filtered = gtk::FilterListModel::new(Some(store.clone()), Some(filter.clone()));
        let sorted = gtk::SortListModel::new(Some(filtered), Some(sorter.clone()));
        let selection = gtk::MultiSelection::new(Some(sorted));

        let size = gtk::Adjustment::new(
            settings
                .thumb_size
                .clamp(grid::MIN_SIZE, grid::MAX_SIZE)
                .into(),
            grid::MIN_SIZE.into(),
            grid::MAX_SIZE.into(),
            1.0,
            16.0,
            0.0,
        );
        let thumbnailer = Thumbnailer::new();
        let grid = Grid::new(&selection, &size, settings.thumb_padding, &thumbnailer);

        let empty = adw::StatusPage::builder()
            .icon_name("folder-pictures-symbolic")
            .build();
        let stack = gtk::Stack::new();
        stack.add_child(&grid.scroller);
        stack.add_child(&empty);

        trace!("building window");
        let tree = FolderTree::new(settings.show_hidden, &[]);
        trace!("folder tree ready");
        let count_label = gtk::Label::builder().xalign(0.0).build();
        let selection_label = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let slider = gtk::Scale::builder()
            .orientation(gtk::Orientation::Horizontal)
            .adjustment(&size)
            .draw_value(false)
            .width_request(140)
            .tooltip_text("Thumbnail size (Ctrl+wheel)")
            .build();
        let statusbar = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(12)
            .css_classes(["fv-statusbar"])
            .build();
        let transfers = transfer::Transfers::new();
        statusbar.append(&transfers.widget);
        statusbar.append(&count_label);
        statusbar.append(&gtk::Separator::new(gtk::Orientation::Vertical));
        statusbar.append(&selection_label);
        statusbar.append(&slider);

        let crumbs = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let crumb_scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::External)
            .vscrollbar_policy(gtk::PolicyType::Never)
            .propagate_natural_width(true)
            .child(&crumbs)
            .build();
        // Keep the deepest folder in view when the path is too long to fit.
        // After layout: set during allocation, the viewport resets it.
        crumb_scroller.hadjustment().connect_changed(|adj| {
            let adj = adj.clone();
            glib::idle_add_local_once(move || adj.set_value(adj.upper() - adj.page_size()));
        });

        let sort_label = gtk::Label::new(None);
        let sort_icon = gtk::Image::new();
        let sort_content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        sort_content.append(&sort_icon);
        sort_content.append(&sort_label);
        let sort_button = gtk::MenuButton::builder()
            .child(&sort_content)
            .menu_model(&sort_menu())
            .tooltip_text("Sort")
            .build();
        // About as wide as the sort and menu buttons and the window controls.
        let search_entry = gtk::SearchEntry::builder()
            .placeholder_text("Search")
            .width_request(260)
            .valign(gtk::Align::Center)
            .build();
        let menu_button = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .menu_model(&main_menu())
            .tooltip_text("Menu")
            .build();
        let show_label = gtk::Label::new(None);
        let show_icon = gtk::Image::new();
        let show_content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        show_content.append(&show_icon);
        show_content.append(&show_label);
        let show_button = gtk::MenuButton::builder()
            .child(&show_content)
            .menu_model(&show_menu())
            .tooltip_text("Show")
            .build();
        // Show floats over the grid's left edge: the spacer before it is as
        // wide as the folder pane (`align_show_button`).
        let show_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        // Back and forward sit in the header bar.
        let back_button = gtk::Button::builder()
            .icon_name("go-previous-symbolic")
            .action_name("win.back")
            .tooltip_text("Back (Alt+Left)")
            .build();
        let forward_button = gtk::Button::builder()
            .icon_name("go-next-symbolic")
            .action_name("win.forward")
            .tooltip_text("Forward (Alt+Right)")
            .build();
        let nav = gtk::Box::builder().build();
        nav.append(&back_button);
        nav.append(&forward_button);
        let show_start = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        show_start.append(&nav);
        show_start.append(&show_spacer);
        show_start.append(&show_button);
        let header = adw::HeaderBar::builder()
            .title_widget(&crumb_scroller)
            .build();
        header.pack_start(&show_start);
        header.pack_end(&menu_button);
        header.pack_end(&sort_button);
        header.pack_end(&search_entry);

        let pane = gtk::Box::new(gtk::Orientation::Vertical, 0);
        tree.widget.set_vexpand(true);
        pane.append(&tree.widget);
        pane.set_visible(settings.pane_visible);
        let paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&pane)
            .end_child(&stack)
            .resize_start_child(false)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .position(settings.pane_width)
            .vexpand(true)
            .build();

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&paned);
        content.append(&statusbar);
        let view = adw::ToolbarView::new();
        view.add_top_bar(&header);
        view.set_content(Some(&content));
        let slideshow = SlideshowOptions {
            interval: settings.slideshow_interval.clamp(1.0, 60.0),
            repeat: settings.slideshow_loop,
            shuffle: settings.slideshow_shuffle,
            stretch: settings.slideshow_stretch,
        };
        let viewer = Viewer::new(
            settings.viewer_black,
            settings.volume,
            settings.viewer_info,
            settings.loop_videos,
            slideshow,
        );
        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&view));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("FastViz")
            .default_width(settings.window_width)
            .default_height(settings.window_height)
            .maximized(settings.maximized)
            .content(&toasts)
            .build();
        let viewer_toasts = adw::ToastOverlay::new();
        viewer_toasts.set_child(Some(&viewer.widget));
        // In the application, so its accelerators and screen-awake requests
        // work; the main window's actions (F5, Ctrl+, ...) work in it too.
        let viewer_window = adw::Window::builder()
            .application(app)
            .title("FastViz")
            .content(&viewer_toasts)
            .build();
        viewer_window.insert_action_group("win", Some(&window));

        let this = Rc::new(Self {
            window,
            paned,
            pane,
            nav,
            history: RefCell::default(),
            walking: Cell::new(false),
            tree,
            grid,
            thumbnailer,
            stack,
            empty,
            store,
            selection,
            sorter,
            sort,
            shuffle,
            sort_label,
            sort_icon,
            show,
            filter,
            search,
            search_entry: search_entry.clone(),
            show_label,
            show_icon,
            show_spacer,
            crumbs,
            count_label,
            selection_label,
            size,
            pane_width: Cell::new(settings.pane_width),
            show_hidden: Cell::new(settings.show_hidden),
            search_subfolders: Cell::new(settings.search_subfolders),
            sub_task: RefCell::default(),
            sub_running: Cell::new(false),
            sub_updating: Cell::new(false),
            startup_folder: Rc::new(RefCell::new(Startup {
                folder: settings.start_folder.as_ref().map(PathBuf::from),
                open_last: settings.open_last_folder,
            })),
            current: RefCell::default(),
            scan_task: RefCell::default(),
            totals: Cell::new([(0, 0); 4]),
            scanning: Cell::new(false),
            startup: Cell::new(true),
            resort_queued: Cell::new(false),
            content,
            toasts,
            clipboard: RefCell::default(),
            viewer,
            viewer_window,
            viewer_toasts,
            viewer_black: Rc::new(Cell::new(settings.viewer_black)),
            volume: Cell::new(settings.volume),
            loop_videos: Cell::new(settings.loop_videos),
            accent: Cell::new(settings.accent),
            slideshow: Cell::new(slideshow),
            pending_open: RefCell::default(),
            watch: RefCell::default(),
            changed: RefCell::default(),
            checking: Cell::new(false),
            recheck_queued: Cell::new(false),
            ops_running: Cell::new(0),
            transfers,
            quitting: Cell::new(false),
            listed: RefCell::default(),
            listing_dirty: Cell::new(false),
        });
        this.setup_actions(&settings);
        this.setup_file_actions();
        this.setup_viewer();
        this.connect_signals();
        search_entry.connect_search_changed(glib::clone!(
            #[weak]
            this,
            move |entry| this.set_search(&entry.text())
        ));
        // Esc in the box clears it and returns to the grid; Enter too.
        search_entry.connect_stop_search(glib::clone!(
            #[weak]
            this,
            move |entry| {
                entry.set_text("");
                this.grid.view.grab_focus();
            }
        ));
        search_entry.connect_activate(glib::clone!(
            #[weak]
            this,
            move |_| {
                this.grid.view.grab_focus();
            }
        ));
        this.update_sort_button();
        this.update_show_button();
        this.align_show_button();

        let start = if settings.open_last_folder {
            settings.last_folder.as_ref()
        } else {
            settings.start_folder.as_ref()
        };
        let start = start.map(PathBuf::from).unwrap_or_else(glib::home_dir);
        match initial {
            Some(path) => this.open_path(path),
            None => {
                // After a restart the remembered folder's drive may not be
                // mounted yet (drives mount on first use): mount it first.
                let then = glib::clone!(
                    #[weak]
                    this,
                    #[strong]
                    start,
                    move |mounted| {
                        this.navigate(if mounted { start } else { glib::home_dir() }, true)
                    }
                );
                if !this.tree.mount_for(&start, then) {
                    this.navigate(start, true);
                }
            }
        }
        this
    }

    /// Opens `path` from the file manager or the command line: a folder in
    /// the grid, a file in its folder (fullscreen if it's a photo or video).
    pub fn open_path(self: &Rc<Self>, path: PathBuf) {
        let (folder, file) = if path.is_dir() {
            (path, None)
        } else {
            match path.parent() {
                Some(folder) => (folder.to_path_buf(), Some(path)),
                None => return,
            }
        };
        let here = self.current.borrow().as_ref() == Some(&folder);
        // Another file in this folder replaces the one on screen in place.
        if !here || file.is_none() {
            self.viewer.close();
        }
        self.pending_open.replace(file);
        if here && !self.scanning.get() {
            self.open_pending();
        } else {
            self.navigate(folder, true);
        }
    }

    /// Shows the file waiting from `open_path` if the grid lists it yet.
    fn open_pending(self: &Rc<Self>) {
        let Some(path) = self.pending_open.borrow().clone() else {
            return;
        };
        let find = || {
            (0..self.selection.n_items()).find_map(|position| {
                let item = self.selection.item(position).and_downcast::<FileItem>()?;
                (item.entry().path == path).then_some((position, item))
            })
        };
        let mut found = find();
        // Hidden by the Show filter: show everything rather than not open it.
        if found.is_none()
            && self.show.get() != Show::All
            && self
                .store
                .iter::<FileItem>()
                .flatten()
                .any(|item| item.entry().path == path)
        {
            self.set_show(Show::All);
            found = find();
        }
        let Some((position, item)) = found else {
            return;
        };
        self.pending_open.take();
        if item.entry().kind.is_media() {
            self.open_viewer(position);
        } else {
            self.grid.view.scroll_to(
                position,
                gtk::ListScrollFlags::SELECT | gtk::ListScrollFlags::FOCUS,
                None,
            );
        }
    }

    pub fn present(&self) {
        if trace::enabled() {
            self.window.connect_map(|window| {
                let Some(clock) = window.frame_clock() else {
                    return;
                };
                let handler = Rc::new(Cell::new(None));
                let id = clock.connect_after_paint(glib::clone!(
                    #[strong]
                    handler,
                    move |clock| {
                        trace!("first paint");
                        if let Some(id) = handler.take() {
                            clock.disconnect(id);
                        }
                    }
                ));
                handler.set(Some(id));
            });
        }
        self.window.present();
        self.grid.view.grab_focus();
        // The viewer stays in front (a file opened from outside, or a second
        // launch while viewing).
        if self.viewer.is_open() {
            self.viewer_window.present();
        }
        let (window, viewer_window) = (self.window.clone(), self.viewer_window.clone());
        trace::snapshot_on_request(
            move || {
                if viewer_window.is_visible() {
                    viewer_window.upcast()
                } else {
                    window.clone().upcast()
                }
            },
            1500,
        );
        trace::autoscroll_on_request(&self.grid.scroller);
    }

    fn setup_actions(self: &Rc<Self>, settings: &Settings) {
        let sort_by = gio::SimpleAction::new_stateful(
            "sort-by",
            Some(glib::VariantTy::STRING),
            &settings.sort_key.id().to_variant(),
        );
        sort_by.connect_activate(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |action, param| {
                let Some(key) = param.and_then(|p| p.str()).and_then(SortKey::from_id) else {
                    return;
                };
                action.set_state(&key.id().to_variant());
                this.set_sort(key, this.sort.get().1);
            }
        ));

        let sort_ascending = gio::SimpleAction::new_stateful(
            "sort-ascending",
            Some(glib::VariantTy::BOOLEAN),
            &settings.sort_ascending.to_variant(),
        );
        sort_ascending.connect_activate(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |action, param| {
                let Some(ascending) = param.and_then(|p| p.get::<bool>()) else {
                    return;
                };
                action.set_state(&ascending.to_variant());
                this.set_sort(this.sort.get().0, ascending);
            }
        ));

        let show_files = gio::SimpleAction::new_stateful(
            "show-files",
            Some(glib::VariantTy::STRING),
            &settings.show.id().to_variant(),
        );
        show_files.connect_activate(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, param| {
                if let Some(show) = param.and_then(|p| p.str()).and_then(Show::from_id) {
                    this.set_show(show);
                }
            }
        ));

        let show_hidden = toggle_action(
            "show-hidden",
            settings.show_hidden,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |show| {
                    this.show_hidden.set(show);
                    this.tree.set_show_hidden(show);
                    this.reload();
                }
            ),
        );

        let show_pane = toggle_action(
            "show-pane",
            settings.pane_visible,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |show| {
                    if !show {
                        this.pane_width.set(this.paned.position());
                    }
                    this.pane.set_visible(show);
                    if show {
                        this.paned.set_position(this.pane_width.get());
                    }
                    this.align_show_button();
                }
            ),
        );

        let shuffle = toggle_action(
            "shuffle",
            false,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |on| this.set_shuffle(on)
            ),
        );

        let search_subfolders = toggle_action(
            "search-subfolders",
            settings.search_subfolders,
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |on| {
                    this.search_subfolders.set(on);
                    this.restart_sub_search();
                    this.update_count_status();
                    this.update_empty();
                }
            ),
        );

        let preferences = gio::SimpleAction::new("preferences", None);
        preferences.connect_activate(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _| {
                prefs::present(
                    &this.front(),
                    &this.startup_folder,
                    this.current.borrow().clone(),
                    prefs::Choices {
                        accent: this.accent.get(),
                        on_accent: Box::new(glib::clone!(
                            #[weak]
                            this,
                            move |accent| {
                                this.accent.set(accent);
                                accent::apply(accent);
                            }
                        )),
                        padding: this.grid.padding(),
                        on_padding: Box::new(glib::clone!(
                            #[weak]
                            this,
                            move |padding| this.grid.set_padding(padding)
                        )),
                        black: this.viewer_black.get(),
                        on_black: Box::new(glib::clone!(
                            #[weak]
                            this,
                            move |black| this.set_viewer_black(black)
                        )),
                        loop_videos: this.loop_videos.get(),
                        on_loop_videos: Box::new(glib::clone!(
                            #[weak]
                            this,
                            move |on| {
                                this.loop_videos.set(on);
                                this.viewer.set_loop_videos(on);
                            }
                        )),
                        slideshow: this.slideshow.get(),
                        on_slideshow: Box::new(glib::clone!(
                            #[weak]
                            this,
                            move |options| {
                                this.slideshow.set(options);
                                this.viewer.set_slideshow_options(options);
                            }
                        )),
                    },
                )
            }
        ));

        let slideshow = gio::SimpleAction::new("slideshow", None);
        slideshow.connect_activate(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _| this.start_slideshow()
        ));

        for (name, step) in [("back", -1isize), ("forward", 1)] {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, _| this.walk(step)
            ));
            action.set_enabled(false);
            self.window.add_action(&action);
        }

        let go_up = gio::SimpleAction::new("go-up", None);
        go_up.connect_activate(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _| {
                let parent = this
                    .current
                    .borrow()
                    .as_ref()
                    .and_then(|p| p.parent())
                    .map(Path::to_path_buf);
                if let Some(parent) = parent {
                    this.navigate(parent, true);
                }
            }
        ));

        for action in [
            sort_by,
            sort_ascending,
            show_files,
            show_hidden,
            show_pane,
            shuffle,
            search_subfolders,
            preferences,
            slideshow,
            go_up,
        ] {
            self.window.add_action(&action);
        }
    }

    fn connect_signals(self: &Rc<Self>) {
        // Double-click or Enter: folders open in place, other files in their
        // default app, photos and videos fullscreen.
        self.grid.view.connect_activate(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, position| {
                let Some(item) = this.selection.item(position).and_downcast::<FileItem>() else {
                    return;
                };
                let entry = item.entry();
                match entry.kind {
                    Kind::Folder => this.navigate(entry.path.clone(), true),
                    Kind::Other => {
                        let file = gio::File::for_path(&entry.path);
                        gtk::FileLauncher::new(Some(&file)).launch(
                            Some(&this.window),
                            None::<&gio::Cancellable>,
                            |_| {},
                        );
                    }
                    Kind::Image | Kind::Video => this.open_viewer(position),
                }
            }
        ));

        self.thumbnailer.connect_meta(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |item| this.meta_arrived(item)
        ));

        self.store.connect_items_changed(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _, _, _| {
                if !this.sub_updating.get() {
                    this.listing_dirty.set(true);
                }
            }
        ));

        self.tree.connect_selected(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |path| this.navigate(path, false)
        ));
        self.tree.connect_error(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |message| {
                let toast = adw::Toast::builder().title(message).timeout(8).build();
                this.toast(toast);
            }
        ));

        self.selection.connect_selection_changed(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _, _| this.update_selection_status()
        ));

        // Show follows the pane divider; after layout, as the paned can
        // report a new position while allocating.
        self.paned.connect_position_notify(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| {
                glib::idle_add_local_once(glib::clone!(
                    #[weak]
                    this,
                    move || this.align_show_button()
                ));
            }
        ));

        self.size.connect_value_changed(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |adj| this.grid.set_size(adj.value().round() as i32)
        ));

        self.window.connect_realize(|window| {
            let backend = WidgetExt::display(window).type_().name();
            let renderer = window.renderer().map_or("none", |r| r.type_().name());
            trace!("window realized: {backend}, {renderer}");
        });

        // The handler holds the only strong reference, keeping `self` alive
        // for the window's lifetime.
        let this = self.clone();
        self.window.connect_close_request(move |_| {
            // Files being copied, moved or deleted: ask first.
            if this.hold_close() {
                return glib::Propagation::Stop;
            }
            this.save_settings();
            this.save_listing(true);
            // Or the hidden viewer window would keep the app running.
            this.viewer_window.destroy();
            glib::Propagation::Proceed
        });
        // Closing the viewer window (Alt+F4) quits, as it did when the viewer
        // was in the main window.
        self.viewer_window.connect_close_request(glib::clone!(
            #[weak(rename_to = window)]
            self.window,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_| {
                window.close();
                glib::Propagation::Stop
            }
        ));
    }

    /// The window on screen: the viewer's while it is open. Dialogs that can
    /// come up while viewing are presented over it.
    fn front(&self) -> gtk::Window {
        if self.viewer_window.is_visible() {
            self.viewer_window.clone().upcast()
        } else {
            self.window.clone().upcast()
        }
    }

    /// Shows `toast` over the window on screen.
    fn toast(&self, toast: adw::Toast) {
        if self.viewer_window.is_visible() {
            self.viewer_toasts.add_toast(toast);
        } else {
            self.toasts.add_toast(toast);
        }
    }

    /// Shows `path` in the grid. `reveal` also selects it in the folder tree.
    fn navigate(self: &Rc<Self>, path: PathBuf, reveal: bool) {
        if self.current.borrow().as_ref() == Some(&path) {
            return;
        }
        trace!(
            "navigate: {} (from {:?}, reveal {reveal}, walking {})",
            path.display(),
            self.current.borrow(),
            self.walking.get()
        );
        if !self.walking.get()
            && self.history.borrow().0.get(self.history.borrow().1) != Some(&path)
        {
            let mut history = self.history.borrow_mut();
            let (list, at) = &mut *history;
            if !list.is_empty() {
                list.truncate(*at + 1);
            }
            list.push(path.clone());
            *at = list.len() - 1;
        }
        self.update_nav_actions();
        if let Some(task) = self.scan_task.take() {
            task.abort();
        }
        // Changes made while it was open, for the next visit.
        self.save_listing(false);
        self.listed.replace(None);
        self.watch.take();
        self.changed.borrow_mut().clear();
        // A shuffle is for the folder it was asked in.
        self.end_shuffle();
        // A search is for the folder it was typed in.
        self.stop_sub_search();
        if !self.search.borrow().is_empty() {
            self.search.borrow_mut().clear();
            self.search_entry.set_text("");
        }
        self.store.remove_all();
        let rotational = storage::is_rotational(&path);
        trace!("storage: rotational = {rotational:?}");
        self.thumbnailer.reset(rotational);
        self.totals.set([(0, 0); 4]);
        self.scanning.set(true);
        self.update_count_status();
        self.selection_label.set_text("");
        self.stack.set_visible_child(&self.grid.scroller);
        self.set_crumbs(&path);
        if reveal {
            self.tree.reveal(&path);
        }
        self.window
            .set_title(Some(&format!("{} — FastViz", display_name(&path))));
        self.current.replace(Some(path.clone()));

        trace!("scan start: {}", path.display());
        let started = Instant::now();
        let hidden = self.show_hidden.get();
        let scan = scan::start(path.clone(), hidden);
        let weak = Rc::downgrade(self);
        let task = glib::spawn_future_local(async move {
            let mut first = true;
            while let Ok(msg) = scan.rx.recv().await {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                match msg {
                    ScanMsg::Listing(entries) => {
                        let count = entries.len();
                        this.add_entries(entries);
                        // It is what the cache has.
                        this.listing_dirty.set(false);
                        this.open_pending();
                        trace!(
                            "scan: listing of {count} items shown after {:.1} ms",
                            started.elapsed().as_secs_f64() * 1e3
                        );
                    }
                    ScanMsg::Opened => this.start_watch(&path),
                    ScanMsg::Changes { found, gone } => {
                        // The scan's own view of these paths: nothing to wait for.
                        this.update_items(found, &gone);
                        this.open_pending();
                    }
                    ScanMsg::Batch(entries) => {
                        if first {
                            first = false;
                            trace!(
                                "scan first batch: {} items after {:.1} ms",
                                entries.len(),
                                started.elapsed().as_secs_f64() * 1e3
                            );
                        }
                        let batch_started = Instant::now();
                        let count = entries.len();
                        this.add_entries(entries);
                        this.open_pending();
                        trace!(
                            "scan batch: {count} items inserted in {:.1} ms",
                            batch_started.elapsed().as_secs_f64() * 1e3
                        );
                    }
                    ScanMsg::Done(result) => {
                        trace!(
                            "scan done: {} items in {:.1} ms",
                            this.store.n_items(),
                            started.elapsed().as_secs_f64() * 1e3
                        );
                        if result.is_ok() {
                            this.listed.replace(Some((path.clone(), hidden)));
                        }
                        this.scan_done(result);
                        return;
                    }
                }
            }
        });
        self.scan_task.replace(Some(task));
    }

    /// Back (-1) or forward (+1) through the folders visited.
    fn walk(self: &Rc<Self>, step: isize) {
        let target = {
            let mut history = self.history.borrow_mut();
            let (list, at) = &mut *history;
            let Some(next) = at.checked_add_signed(step).filter(|n| *n < list.len()) else {
                return;
            };
            *at = next;
            list[next].clone()
        };
        self.walking.set(true);
        self.navigate(target, true);
        self.walking.set(false);
    }

    fn update_nav_actions(&self) {
        let (len, at) = {
            let history = self.history.borrow();
            (history.0.len(), history.1)
        };
        let enable = |name: &str, on: bool| {
            if let Some(action) = self
                .window
                .lookup_action(name)
                .and_downcast::<gio::SimpleAction>()
            {
                action.set_enabled(on);
            }
        };
        enable("back", at > 0);
        enable("forward", at + 1 < len);
    }

    /// Rescans the current folder (e.g. after toggling hidden files).
    fn reload(self: &Rc<Self>) {
        if let Some(path) = self.current.take() {
            self.navigate(path, true);
        }
    }

    fn add_entries(&self, entries: Vec<scan::Entry>) {
        self.tally(&entries, false);
        let items: Vec<FileItem> = entries.into_iter().map(FileItem::new).collect();
        self.thumbnailer.register(&items);
        if self.sort.get().0.needs_meta() {
            self.thumbnailer.want_metadata(&items);
        }
        self.keeping_top(|| self.store.extend_from_slice(&items));
        self.update_count_status();
    }

    /// Runs `change` to the model; if the grid was scrolled to the top it
    /// stays there. Otherwise GTK keeps its anchor item in view, so items
    /// sorting in above it would drag the view down the folder.
    fn keeping_top(&self, change: impl FnOnce()) {
        let at_top = self.grid.scroller.vadjustment().value() < 1.0;
        change();
        if at_top && self.selection.n_items() > 0 {
            self.grid
                .view
                .scroll_to(0, gtk::ListScrollFlags::NONE, None);
        }
    }

    fn meta_arrived(self: &Rc<Self>, item: &FileItem) {
        if self.sort.get().0.needs_meta()
            && self.shuffle.get().is_none()
            && !self.resort_queued.replace(true)
        {
            // Re-sort live as metadata streams in, at most a few times a second.
            glib::timeout_add_local_once(
                Duration::from_millis(300),
                glib::clone!(
                    #[weak(rename_to = this)]
                    self,
                    move || {
                        this.resort_queued.set(false);
                        this.keeping_top(|| this.sorter.changed(gtk::SorterChange::Different));
                        this.thumbnailer.order_changed();
                    }
                ),
            );
        }
        let selected = self.selection.selection();
        if selected.size() == 1
            && self.selection.item(selected.nth(0)).as_ref() == Some(item.upcast_ref())
        {
            self.update_selection_status();
        }
    }

    fn scan_done(self: &Rc<Self>, result: Result<(), String>) {
        self.scan_task.take();
        // Not listed (e.g. a hidden file with hidden files off): just the folder.
        self.pending_open.take();
        self.thumbnailer.scan_finished();
        self.scanning.set(false);
        self.update_count_status();
        let startup = self.startup.replace(false);
        if result.is_err() && self.store.n_items() > 0 {
            // The saved listing of a folder that can't be opened now.
            self.store.remove_all();
            self.totals.set([(0, 0); 4]);
            self.update_count_status();
        }
        // Saved for next time if the scan found it different.
        self.save_listing(false);
        self.check_changed();
        match result {
            // The remembered folder is gone (e.g. its drive isn't mounted): use Home.
            Err(_) if startup => {
                let this = self.clone();
                glib::idle_add_local_once(move || this.navigate(glib::home_dir(), true));
            }
            Err(error) => {
                self.empty.set_title("Can't Open Folder");
                self.empty.set_description(Some(&error));
                self.stack.set_visible_child(&self.empty);
            }
            Ok(()) => self.update_empty(),
        }
    }

    /// Starts watching the open folder (once the scan has opened it, so the
    /// watch's path lookup on the UI thread can't wait on a sleeping drive).
    fn start_watch(self: &Rc<Self>, dir: &Path) {
        if self.current.borrow().as_deref() != Some(dir) {
            return;
        }
        let weak = Rc::downgrade(self);
        let watch = FolderWatch::new(dir, move |paths| {
            if let Some(this) = weak.upgrade() {
                this.changed.borrow_mut().extend(paths);
                this.check_changed();
            }
        });
        self.watch.replace(watch);
    }

    /// Looks at the paths the watch reported (one stat each, on a worker)
    /// and updates the grid, unless a scan or file operation is running:
    /// then once it is done.
    fn check_changed(self: &Rc<Self>) {
        if self.scanning.get() || self.ops_running.get() > 0 || self.checking.get() {
            return;
        }
        let paths: Vec<PathBuf> = {
            let mut changed = self.changed.borrow_mut();
            // Files the viewer is rotating or cropping: it replaces their items itself.
            let (wait, now): (HashSet<PathBuf>, HashSet<PathBuf>) = changed
                .drain()
                .partition(|path| self.viewer.is_editing(path));
            *changed = wait;
            now.into_iter().collect()
        };
        if !self.changed.borrow().is_empty() && !self.recheck_queued.replace(true) {
            glib::timeout_add_local_once(
                Duration::from_secs(1),
                glib::clone!(
                    #[weak(rename_to = this)]
                    self,
                    move || {
                        this.recheck_queued.set(false);
                        this.check_changed();
                    }
                ),
            );
        }
        if paths.is_empty() {
            return;
        }
        self.checking.set(true);
        let folder = self.current.borrow().clone();
        let show_hidden = self.show_hidden.get();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let checked = gio::spawn_blocking(move || {
                let mut found = Vec::new();
                let mut gone = Vec::new();
                for path in paths {
                    match scan::entry_for(&path) {
                        Some(entry) if show_hidden || !scan::is_hidden(&entry.name) => {
                            found.push(entry);
                        }
                        _ => gone.push(path),
                    }
                }
                (found, gone)
            })
            .await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            this.checking.set(false);
            if let Ok((found, gone)) = checked
                && *this.current.borrow() == folder
            {
                trace!("watch: {} found, {} gone", found.len(), gone.len());
                this.update_items(found, &gone);
            }
            this.check_changed();
        });
    }

    /// Brings the grid in line with the disk for some paths: each `found`
    /// entry is added, or replaces the item at its path if that differs
    /// (date, size, kind); items at `gone` paths are removed. Files the
    /// viewer is editing are left to it.
    fn update_items(&self, found: Vec<scan::Entry>, gone: &[PathBuf]) {
        let present: HashMap<PathBuf, FileItem> = self
            .store
            .iter::<FileItem>()
            .flatten()
            .map(|item| (item.entry().path.clone(), item))
            .collect();
        let mut remove: HashSet<PathBuf> = gone
            .iter()
            .filter(|path| present.contains_key(*path) && !self.viewer.is_editing(path))
            .cloned()
            .collect();
        let mut replaced: Vec<FileItem> = Vec::new();
        let mut added = Vec::new();
        for entry in found {
            match present.get(&entry.path) {
                None => added.push(entry),
                Some(old) if old.entry().signature() != entry.signature() => {
                    if self.viewer.is_editing(&entry.path) {
                        continue;
                    }
                    remove.insert(entry.path.clone());
                    replaced.push(old.clone());
                    added.push(entry);
                }
                Some(_) => {}
            }
        }
        if remove.is_empty() && added.is_empty() {
            return;
        }
        trace!(
            "grid: {} added, {} replaced, {} removed",
            added.len() - replaced.len(),
            replaced.len(),
            remove.len() - replaced.len()
        );
        // Replaced items stay selected.
        let reselect: HashSet<PathBuf> = if replaced.is_empty() {
            HashSet::new()
        } else {
            let selected = self.selection.selection();
            gtk::BitsetIter::init_first(&selected)
                .map(|(iter, first)| {
                    std::iter::once(first)
                        .chain(iter)
                        .filter_map(|p| self.selection.item(p).and_downcast::<FileItem>())
                        .map(|item| item.entry().path.clone())
                        .filter(|path| remove.contains(path))
                        .collect()
                })
                .unwrap_or_default()
        };
        let gone_folders: Vec<PathBuf> = remove
            .iter()
            .filter(|path| present[*path].entry().kind == Kind::Folder)
            .cloned()
            .collect();
        let new_folders: Vec<PathBuf> = added
            .iter()
            .filter(|e| e.kind == Kind::Folder)
            .map(|e| e.path.clone())
            .collect();

        self.keeping_top(|| {
            self.remove_where(|item| remove.contains(&item.entry().path), true);
            self.tally(&added, false);
            let items: Vec<FileItem> = added.into_iter().map(FileItem::new).collect();
            self.thumbnailer.register(&items);
            // Dimensions and dates for the status bar and metadata sorts.
            self.thumbnailer.want_metadata(&items);
            self.store.extend_from_slice(&items);
            for old in &replaced {
                if let Some(new) = items.iter().find(|i| i.entry().path == old.entry().path) {
                    self.viewer.item_replaced(old, new);
                }
            }
            for path in &reselect {
                let position = (0..self.selection.n_items()).find(|&p| {
                    self.selection
                        .item(p)
                        .and_downcast::<FileItem>()
                        .is_some_and(|item| &item.entry().path == path)
                });
                if let Some(position) = position {
                    self.selection.select_item(position, false);
                }
            }
        });
        self.tree.update_folders(&new_folders, &gone_folders);
        self.update_count_status();
        self.update_empty();
    }

    /// Removes store items matching `pred` in contiguous runs, back to front,
    /// so FilterListModel/SortListModel process a batch removal in one splice per run.
    pub(super) fn remove_where(&self, pred: impl Fn(&FileItem) -> bool, tally: bool) {
        let mut run_end = None;
        for index in (0..=self.store.n_items()).rev() {
            let removing = index > 0
                && self
                    .store
                    .item(index - 1)
                    .and_downcast::<FileItem>()
                    .is_some_and(|item| {
                        let matched = pred(&item);
                        if matched && tally {
                            self.tally([item.entry()], true);
                        }
                        matched
                    });
            match (removing, run_end) {
                (true, None) => run_end = Some(index),
                (false, Some(end)) => {
                    self.store.splice(index, end - index, &[] as &[FileItem]);
                    run_end = None;
                }
                _ => {}
            }
        }
    }

    /// Saves the open folder's listing for its next visit if it changed;
    /// `now` writes it on this thread (when the app closes).
    fn save_listing(&self, now: bool) {
        let Some((dir, hidden)) = self.listed.borrow().clone() else {
            return;
        };
        if !self.listing_dirty.replace(false) {
            return;
        }
        // Not the subfolder search's results.
        let items: Vec<FileItem> = self.store.iter::<FileItem>().flatten().collect();
        let data = scan::encode_listing(
            items
                .iter()
                .map(FileItem::entry)
                .filter(|e| e.path.parent() == Some(dir.as_path())),
        );
        trace!("listing saved: {} ({} bytes)", dir.display(), data.len());
        if now {
            if let Err(e) = cache::save_listing(&dir, hidden, &data) {
                eprintln!("Couldn't save the folder listing: {e}");
            }
        } else {
            self.thumbnailer.save_listing(dir, hidden, data);
        }
    }

    /// Adds entries to the folder's totals, or subtracts them if `removed`.
    fn tally<'a>(&self, entries: impl IntoIterator<Item = &'a scan::Entry>, removed: bool) {
        let mut totals = self.totals.get();
        for entry in entries {
            let (count, bytes) = &mut totals[entry.kind as usize];
            if removed {
                *count = count.saturating_sub(1);
                *bytes = bytes.saturating_sub(entry.size);
            } else {
                *count += 1;
                *bytes += entry.size;
            }
        }
        self.totals.set(totals);
    }

    /// Shows the grid, or a page saying why there is nothing in it.
    fn update_empty(&self) {
        if self.scanning.get() || self.selection.n_items() > 0 {
            self.stack.set_visible_child(&self.grid.scroller);
            return;
        }
        if self.store.n_items() == 0 {
            self.empty.set_title("Empty Folder");
            self.empty.set_description(None);
        } else {
            self.empty.set_title(match self.show.get() {
                _ if !self.search.borrow().is_empty() => "No Matches",
                Show::Pictures => "No Pictures",
                Show::Videos => "No Videos",
                _ => "No Pictures or Videos",
            });
            let searching = !self.search.borrow().is_empty();
            self.empty.set_description(Some(if searching {
                "Clear the search box to see everything"
            } else {
                "Choose “All Files” at the top left to see everything"
            }));
        }
        self.stack.set_visible_child(&self.empty);
    }

    /// Shows only names containing `text` (case-insensitive); empty shows all.
    fn set_search(self: &Rc<Self>, text: &str) {
        let text = text.trim().to_lowercase();
        if *self.search.borrow() == text {
            return;
        }
        *self.search.borrow_mut() = text;
        self.restart_sub_search();
        self.filter.changed(gtk::FilterChange::Different);
        self.thumbnailer.order_changed();
        self.update_count_status();
        self.update_empty();
        self.show_selection_or_top();
    }

    /// Stops a subfolder search, if one runs, and drops its results.
    fn stop_sub_search(&self) {
        self.sub_running.set(false);
        if let Some(task) = self.sub_task.take() {
            task.abort();
        }
    }

    /// Stops and clears the subfolder results, then searches the open
    /// folder's subfolders for the current text (after a short pause, so
    /// typing doesn't start a walk per key).
    fn restart_sub_search(self: &Rc<Self>) {
        self.stop_sub_search();
        // Everything in the store from outside the open folder is a result.
        let folder = self.current.borrow().clone();
        self.sub_updating.set(true);
        self.remove_where(
            |item| item.entry().path.parent() != folder.as_deref(),
            false,
        );
        self.sub_updating.set(false);
        let needle = self.search.borrow().clone();
        let Some(folder) = folder.filter(|_| self.search_subfolders.get() && !needle.is_empty())
        else {
            return;
        };
        self.sub_running.set(true);
        let weak = Rc::downgrade(self);
        let show_hidden = self.show_hidden.get();
        let task = glib::spawn_future_local(async move {
            glib::timeout_future(Duration::from_millis(250)).await;
            let Some(this) = weak.upgrade() else {
                return;
            };
            let scan = scan::search(folder, needle, show_hidden);
            drop(this);
            while let Ok(msg) = scan.rx.recv().await {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                match msg {
                    ScanMsg::Batch(entries) => {
                        let items: Vec<FileItem> = entries.into_iter().map(FileItem::new).collect();
                        this.thumbnailer.register(&items);
                        if this.sort.get().0.needs_meta() {
                            this.thumbnailer.want_metadata(&items);
                        }
                        this.sub_updating.set(true);
                        this.keeping_top(|| this.store.extend_from_slice(&items));
                        this.sub_updating.set(false);
                    }
                    ScanMsg::Done(_) => {
                        this.sub_running.set(false);
                    }
                    // Only folder scans send these.
                    ScanMsg::Listing(_) | ScanMsg::Opened | ScanMsg::Changes { .. } => {}
                }
                this.update_count_status();
                this.update_empty();
            }
        });
        self.sub_task.replace(Some(task));
    }

    /// Shows only pictures, videos or both (folders always), or everything.
    fn set_show(&self, show: Show) {
        if let Some(action) = self
            .window
            .lookup_action("show-files")
            .and_downcast::<gio::SimpleAction>()
        {
            action.set_state(&show.id().to_variant());
        }
        if self.show.replace(show) == show {
            return;
        }
        self.filter.changed(gtk::FilterChange::Different);
        self.thumbnailer.order_changed();
        self.update_show_button();
        self.update_count_status();
        self.update_empty();
        self.show_selection_or_top();
    }

    /// Keeps the Show button over the grid's left edge: the header and the
    /// grid start at the same x, so the spacer is as wide as the pane plus
    /// the handle after it.
    fn align_show_button(&self) {
        let width = if self.pane.get_visible() {
            let handle = std::iter::successors(self.paned.first_child(), |w| w.next_sibling())
                .find(|w| w.css_name() == "separator")
                .map_or(0, |w| w.measure(gtk::Orientation::Horizontal, -1).0);
            self.paned.position() + handle
        } else {
            0
        };
        // Show starts at the grid's edge, after the back/forward buttons.
        let nav = self.nav.measure(gtk::Orientation::Horizontal, -1).1;
        self.show_spacer.set_width_request((width - nav).max(0));
    }

    fn update_show_button(&self) {
        let show = self.show.get();
        self.show_label.set_text(show.label());
        self.show_icon.set_icon_name(Some(show.icon()));
    }

    fn set_sort(&self, key: SortKey, ascending: bool) {
        self.sort.set((key, ascending));
        self.end_shuffle();
        if key.needs_meta() {
            let items: Vec<FileItem> = self.store.iter::<FileItem>().flatten().collect();
            self.thumbnailer.want_metadata(&items);
        } else {
            self.thumbnailer.cancel_metadata();
        }
        self.resort(key.id());
    }

    /// Puts this folder's items in random order (folders stay first) until a
    /// sort is picked or another folder opens; each time on, a new order.
    fn set_shuffle(&self, on: bool) {
        let seed = on.then(|| u64::from(glib::random_int()) << 32 | u64::from(glib::random_int()));
        self.shuffle.set(seed);
        self.resort(if on {
            "shuffle"
        } else {
            self.sort.get().0.id()
        });
    }

    /// Back to the chosen sort: a sort was picked or another folder opened.
    fn end_shuffle(&self) {
        if self.shuffle.take().is_none() {
            return;
        }
        if let Some(action) = self
            .window
            .lookup_action("shuffle")
            .and_downcast::<gio::SimpleAction>()
        {
            action.set_state(&false.to_variant());
        }
        self.update_sort_button();
    }

    /// Applies a changed order and shows the selection (or the top) in it.
    fn resort(&self, order: &str) {
        let started = Instant::now();
        self.sorter.changed(gtk::SorterChange::Different);
        self.thumbnailer.order_changed();
        trace!(
            "sorted {} items by {order} in {:.1} ms",
            self.selection.n_items(),
            started.elapsed().as_secs_f64() * 1e3
        );
        self.update_sort_button();
        self.show_selection_or_top();
    }

    /// After a new order or filter: the grid would otherwise stay on its old
    /// top item, now somewhere else.
    fn show_selection_or_top(&self) {
        if self.selection.n_items() > 0 {
            let selected = self.selection.selection();
            let target = if selected.is_empty() {
                0
            } else {
                selected.minimum()
            };
            self.grid
                .view
                .scroll_to(target, gtk::ListScrollFlags::NONE, None);
        }
    }

    fn update_sort_button(&self) {
        if self.shuffle.get().is_some() {
            self.sort_label.set_text("Shuffled");
            self.sort_icon
                .set_icon_name(Some("media-playlist-shuffle-symbolic"));
            return;
        }
        let (key, ascending) = self.sort.get();
        self.sort_label.set_text(key.label());
        // Each order keeps the icon it had before the user renamed the
        // directions: largest first shows an up arrow in Zorin's theme,
        // which names that icon "descending" (Adwaita draws them the other way).
        self.sort_icon.set_icon_name(Some(if ascending {
            "view-sort-descending-symbolic"
        } else {
            "view-sort-ascending-symbolic"
        }));
    }

    fn set_crumbs(self: &Rc<Self>, path: &Path) {
        while let Some(child) = self.crumbs.first_child() {
            self.crumbs.remove(&child);
        }
        let (root, root_name) = self.tree.root_for(path);
        let mut parts = vec![(root.clone(), root_name)];
        if let Ok(rest) = path.strip_prefix(&root) {
            let mut current = root;
            for component in rest.components() {
                current.push(component);
                let name = component.as_os_str().to_string_lossy().into_owned();
                parts.push((current.clone(), name));
            }
        }
        let last = parts.len() - 1;
        for (i, (target, name)) in parts.into_iter().enumerate() {
            if i > 0 {
                let separator = gtk::Label::builder()
                    .label("/")
                    .css_classes(["dim-label", "fv-crumb-separator"])
                    .build();
                self.crumbs.append(&separator);
            }
            let button = gtk::Button::builder()
                .label(name)
                .css_classes(["flat", "fv-crumb"])
                .build();
            if i == last {
                button.add_css_class("fv-crumb-current");
            }
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_| this.navigate(target.clone(), true)
            ));
            self.crumbs.append(&button);
        }
    }

    /// "450 objects [2.1 GB]", or "120 of 450 objects [1.2 GB]" while the
    /// Show filter hides some (the size is of those shown).
    fn update_count_status(&self) {
        let show = self.show.get();
        let (mut shown, mut total, mut bytes) = (0u32, 0u32, 0u64);
        for (kind, (count, size)) in Kind::ALL.into_iter().zip(self.totals.get()) {
            total += count;
            if show.includes(kind) {
                shown += count;
                bytes += size;
            }
        }
        let noun = if total == 1 { "object" } else { "objects" };
        let count = if shown == total {
            group_digits(total.into())
        } else {
            format!(
                "{} of {}",
                group_digits(shown.into()),
                group_digits(total.into())
            )
        };
        let searching = !self.search.borrow().is_empty();
        let mut text = if searching && self.search_subfolders.get() && !self.scanning.get() {
            let matches = self.selection.n_items();
            let noun = if matches == 1 { "object" } else { "objects" };
            let more = if self.sub_running.get() {
                ", searching subfolders…"
            } else {
                " (with subfolders)"
            };
            format!("{} {noun} match{more}", group_digits(matches.into()))
        } else if searching && !self.scanning.get() {
            format!(
                "{} of {} {noun} match",
                group_digits(self.selection.n_items().into()),
                group_digits(total.into())
            )
        } else {
            format!("{count} {noun} [{}]", glib::format_size(bytes))
        };
        if self.scanning.get() {
            text.insert_str(0, "Loading… ");
        }
        self.count_label.set_text(&text);
    }

    fn update_selection_status(&self) {
        let selected = self.selection.selection();
        let text = match selected.size() {
            0 => String::new(),
            1 => self
                .selection
                .item(selected.nth(0))
                .and_downcast::<FileItem>()
                .map(|item| describe(&item, self.sort.get().0 == SortKey::Taken))
                .unwrap_or_default(),
            n => {
                let mut bytes = 0;
                if let Some((iter, first)) = gtk::BitsetIter::init_first(&selected) {
                    for position in std::iter::once(first).chain(iter) {
                        if let Some(item) = self.selection.item(position).and_downcast::<FileItem>()
                        {
                            bytes += item.entry().size;
                        }
                    }
                }
                format!(
                    "{} selected [{}]",
                    group_digits(n),
                    glib::format_size(bytes)
                )
            }
        };
        self.selection_label.set_text(&text);
    }

    fn save_settings(&self) {
        let (sort_key, sort_ascending) = self.sort.get();
        let (window_width, window_height) = self.window.default_size();
        let pane_visible = self.pane.get_visible();
        let startup = self.startup_folder.borrow();
        Settings {
            last_folder: self
                .current
                .borrow()
                .as_ref()
                .and_then(|p| p.to_str())
                .map(String::from),
            start_folder: startup
                .folder
                .as_ref()
                .and_then(|p| p.to_str())
                .map(String::from),
            open_last_folder: startup.open_last,
            window_width,
            window_height,
            maximized: self.window.is_maximized(),
            pane_width: if pane_visible {
                self.paned.position()
            } else {
                self.pane_width.get()
            },
            pane_visible,
            show_hidden: self.show_hidden.get(),
            search_subfolders: self.search_subfolders.get(),
            sort_key,
            sort_ascending,
            show: self.show.get(),
            thumb_size: self.size.value().round() as i32,
            thumb_padding: self.grid.padding(),
            viewer_black: self.viewer_black.get(),
            volume: self.volume.get(),
            viewer_info: self.viewer.info_shown(),
            loop_videos: self.loop_videos.get(),
            accent: self.accent.get(),
            slideshow_interval: self.slideshow.get().interval,
            slideshow_loop: self.slideshow.get().repeat,
            slideshow_shuffle: self.slideshow.get().shuffle,
            slideshow_stretch: self.slideshow.get().stretch,
            // The tree starts collapsed down to the start folder each time.
            expanded: Vec::new(),
        }
        .save();
    }
}

/// A boolean action that flips its state on activation and reports the new value.
fn toggle_action(name: &str, initial: bool, apply: impl Fn(bool) + 'static) -> gio::SimpleAction {
    let action = gio::SimpleAction::new_stateful(name, None, &initial.to_variant());
    action.connect_activate(move |action, _| {
        let value = !action
            .state()
            .and_then(|s| s.get::<bool>())
            .unwrap_or(false);
        action.set_state(&value.to_variant());
        apply(value);
    });
    action
}

fn sort_menu() -> gio::Menu {
    let keys = gio::Menu::new();
    for key in SortKey::ALL {
        let item = gio::MenuItem::new(Some(key.label()), None);
        item.set_action_and_target_value(Some("win.sort-by"), Some(&key.id().to_variant()));
        keys.append_item(&item);
    }
    let order = gio::Menu::new();
    for (label, ascending) in [("Ascending", true), ("Descending", false)] {
        let item = gio::MenuItem::new(Some(label), None);
        item.set_action_and_target_value(Some("win.sort-ascending"), Some(&ascending.to_variant()));
        order.append_item(&item);
    }
    let menu = gio::Menu::new();
    menu.append_section(None, &keys);
    menu.append_section(None, &order);
    menu
}

fn show_menu() -> gio::Menu {
    let media = gio::Menu::new();
    let all = gio::Menu::new();
    for show in Show::ALL {
        let item = gio::MenuItem::new(Some(show.label()), None);
        item.set_action_and_target_value(Some("win.show-files"), Some(&show.id().to_variant()));
        if show == Show::All {
            all.append_item(&item);
        } else {
            media.append_item(&item);
        }
    }
    let menu = gio::Menu::new();
    menu.append_section(None, &media);
    menu.append_section(None, &all);
    menu
}

fn main_menu() -> gio::Menu {
    let menu = gio::Menu::new();
    menu.append(Some("Slideshow"), Some("win.slideshow"));
    menu.append(Some("Shuffle"), Some("win.shuffle"));
    let view = gio::Menu::new();
    view.append(Some("Show Hidden Folders"), Some("win.show-hidden"));
    view.append(Some("Show Folder Pane"), Some("win.show-pane"));
    view.append(Some("Search Subfolders"), Some("win.search-subfolders"));
    menu.append_section(None, &view);
    let app = gio::Menu::new();
    app.append(Some("Preferences"), Some("win.preferences"));
    menu.append_section(None, &app);
    menu
}

/// Status-bar summary of one item: name, date, format, dimensions and size.
/// The date is when it was taken if sorting by that, else when modified.
fn describe(item: &FileItem, taken: bool) -> String {
    let entry = item.entry();
    if entry.kind == Kind::Folder {
        let date = glib::DateTime::from_unix_local(entry.mtime)
            .and_then(|d| d.format("%Y-%m-%d %H:%M"))
            .map(|s| s.to_string())
            .unwrap_or_default();
        return [entry.name.as_str(), &date, "Folder"].join("    ");
    }
    let meta = item.meta();
    let time = match meta.and_then(|m| m.taken) {
        Some(taken_at) if taken => taken_at,
        _ => entry.mtime,
    };
    let date = glib::DateTime::from_unix_local(time)
        .and_then(|d| d.format("%Y-%m-%d %H:%M"))
        .map(|s| s.to_string())
        .unwrap_or_default();
    let mut parts = vec![entry.name.clone(), date, item.format().to_owned()];
    if let Some(meta) = meta {
        parts.push(format!("{} × {}", meta.width, meta.height));
    }
    parts.push(glib::format_size(entry.size).to_string());
    parts.join("    ")
}

fn display_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// 4568 -> "4,568".
fn group_digits(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::group_digits;

    #[test]
    fn groups_thousands() {
        assert_eq!(group_digits(0), "0");
        assert_eq!(group_digits(999), "999");
        assert_eq!(group_digits(4568), "4,568");
        assert_eq!(group_digits(1234567), "1,234,567");
    }
}
