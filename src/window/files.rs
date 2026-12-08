//! Cut, copy, paste, rename, delete and new folders in the grid, and the
//! same for folders in the tree: the actions, their shortcuts and context menus,
//! the clipboard, and running `fileops` jobs with progress, in-place grid and
//! tree updates and undo.

use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib, graphene};

use super::{Window, display_name, transfer};
use crate::fileops::{self, Op, Report};
use crate::grid;
use crate::media::Kind;
use crate::model::FileItem;
use crate::scan;

/// GNOME's clipboard format telling a paste whether to copy or move.
const COPIED_FILES: &str = "x-special/gnome-copied-files";

/// Something done to a folder from the tree (its menu or keys).
type FolderAction = fn(&Rc<Window>, PathBuf);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Copy,
    Move,
    Trash,
    Delete,
    Rename,
    NewFolder,
    Restore,
}

/// Changes reported by a running job, applied to the grid in batches.
#[derive(Default)]
struct Pending {
    added: Vec<scan::Entry>,
    removed: HashSet<PathBuf>,
    /// Where the first removed item sat, so the selection can move on from there.
    gap: Option<u32>,
    /// Items the job added, to select when it finishes.
    new_ids: HashSet<u64>,
    /// The first item added, named in a toast when it isn't in view.
    first_added: Option<String>,
}

impl Window {
    pub(super) fn setup_file_actions(self: &Rc<Self>) {
        let add = |name: &str, run: fn(&Rc<Self>)| {
            let action = gio::SimpleAction::new(name, None);
            action.connect_activate(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, _| run(&this)
            ));
            self.window.add_action(&action);
        };
        add("cut", |this| this.copy_selection(true));
        add("copy", |this| this.copy_selection(false));
        add("paste", |this| this.paste());
        add("open-with", |this| this.open_with());
        add("properties", |this| this.show_selection_properties());
        add("new-folder", |this| {
            let folder = this.current.borrow().clone();
            if let Some(folder) = folder {
                this.new_folder(folder);
            }
        });
        // Folder actions from the tree's menu, with the folder as target.
        let add_for_folder = |name: &str, run: FolderAction| {
            let action = gio::SimpleAction::new(name, Some(&PathBuf::static_variant_type()));
            action.connect_activate(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, folder| {
                    if let Some(folder) = folder.and_then(PathBuf::from_variant) {
                        run(&this, folder);
                    }
                }
            ));
            self.window.add_action(&action);
        };
        add_for_folder("cut-folder", |this, folder| this.copy_folder(folder, true));
        add_for_folder("copy-folder", |this, folder| {
            this.copy_folder(folder, false)
        });
        add_for_folder("paste-into", |this, folder| this.paste_into(folder));
        add_for_folder("new-folder-in", |this, folder| this.new_folder(folder));
        add_for_folder("rename-folder", |this, folder| this.rename_folder(folder));
        add_for_folder("trash-folder", |this, folder| {
            this.confirm_trash_folder(folder)
        });
        add_for_folder("folder-properties", |this, folder| {
            this.show_folder_properties(folder)
        });
        add("rename", |this| this.rename_selected());
        add("trash", |this| {
            let paths = this.selected_paths();
            if !paths.is_empty() {
                this.run(Op::Trash(paths), Job::Trash);
            }
        });
        add("delete", |this| {
            let paths = this.selected_paths();
            if !paths.is_empty() {
                this.confirm_delete(paths, false);
            }
        });

        // Shortcuts live on the grid, not the window: window-wide ones would
        // reach the app before a text field, so Delete or Backspace while
        // typing a new name would act on files.
        let grid_keys = shortcuts(&[
            ("<Control>x", "win.cut"),
            ("<Control>c", "win.copy"),
            ("<Control>v", "win.paste"),
            ("F2", "win.rename"),
            ("Delete", "win.trash"),
            ("KP_Delete", "win.trash"),
            ("<Shift>Delete", "win.delete"),
            ("<Shift>KP_Delete", "win.delete"),
            ("<Alt>Return", "win.properties"),
            ("<Alt>KP_Enter", "win.properties"),
            ("<Shift><Control>n", "win.new-folder"),
        ]);
        self.grid.scroller.add_controller(grid_keys);
        let pane_keys = shortcuts(&[("BackSpace", "win.go-up"), ("<Alt>Up", "win.go-up")]);
        self.paned.add_controller(pane_keys);
        // The tree's keys act on its selected folder, which is the open one.
        let tree_keys = gtk::ShortcutController::new();
        let tree_bindings: [(&str, FolderAction); 7] = [
            ("F2", |this, folder| this.rename_folder(folder)),
            ("Delete", |this, folder| this.confirm_trash_folder(folder)),
            ("KP_Delete", |this, folder| {
                this.confirm_trash_folder(folder)
            }),
            ("<Control>x", |this, folder| this.copy_folder(folder, true)),
            ("<Control>c", |this, folder| this.copy_folder(folder, false)),
            ("<Control>v", |this, folder| this.paste_into(folder)),
            ("<Shift><Control>n", |this, folder| this.new_folder(folder)),
        ];
        for (trigger, run) in tree_bindings {
            let action = gtk::CallbackAction::new(glib::clone!(
                #[weak(rename_to = this)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _| {
                    if let Some(folder) = this.tree.selected_folder() {
                        run(&this, folder);
                    }
                    glib::Propagation::Stop
                }
            ));
            tree_keys.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(action),
            ));
        }
        self.tree.widget.add_controller(tree_keys);

        self.grid.connect_context_menu(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |widget, x, y| this.show_context_menu(widget, x, y)
        ));
        self.tree.connect_context_menu(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |widget, x, y, folder| {
                let new = gio::Menu::new();
                new.append_item(&folder_item("New Folder…", "win.new-folder-in", &folder));
                let edit = gio::Menu::new();
                if !this.tree.is_root(&folder) {
                    edit.append_item(&folder_item("Cut", "win.cut-folder", &folder));
                    edit.append_item(&folder_item("Copy", "win.copy-folder", &folder));
                }
                edit.append_item(&folder_item("Paste Into Folder", "win.paste-into", &folder));
                let menu = gio::Menu::new();
                menu.append_section(None, &new);
                menu.append_section(None, &edit);
                if !this.tree.is_root(&folder) {
                    let rename = gio::Menu::new();
                    rename.append_item(&folder_item("Rename…", "win.rename-folder", &folder));
                    menu.append_section(None, &rename);
                    let trash = gio::Menu::new();
                    let item = folder_item("Move to Trash…", "win.trash-folder", &folder);
                    item.set_attribute_value("accel", Some(&"Delete".to_variant()));
                    trash.append_item(&item);
                    menu.append_section(None, &trash);
                }
                let properties = gio::Menu::new();
                properties.append_item(&folder_item(
                    "Properties",
                    "win.folder-properties",
                    &folder,
                ));
                menu.append_section(None, &properties);
                this.popup_menu(&menu, widget, x, y);
            }
        ));
        self.selection.connect_selection_changed(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _, _| this.update_file_actions()
        ));
        self.window.clipboard().connect_changed(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| this.update_file_actions()
        ));
        self.update_file_actions();
    }

    fn update_file_actions(&self) {
        let selected = self.selection.selection().size();
        let enable = |name: &str, enabled: bool| {
            if let Some(action) = self
                .window
                .lookup_action(name)
                .and_downcast::<gio::SimpleAction>()
            {
                action.set_enabled(enabled);
            }
        };
        for name in ["cut", "copy", "trash", "delete"] {
            enable(name, selected > 0);
        }
        enable("rename", selected == 1);
        let formats = self.window.clipboard().formats();
        let files = formats.contains_type(gdk::FileList::static_type())
            || formats.contain_mime_type("text/uri-list")
            || formats.contain_mime_type(COPIED_FILES);
        enable("paste", files);
        enable("paste-into", files);
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        grid::selected(self.selection.upcast_ref())
            .map(|item| item.entry().path.clone())
            .collect()
    }

    /// Right-click → Open With…: our own app chooser (a system one follows
    /// the system theme, not FastViz's dark look) for the one selected item.
    fn open_with(self: &Rc<Self>) {
        let Some(path) = self.selected_paths().into_iter().next() else {
            return;
        };
        let file = gio::File::for_path(&path);
        let content_type = if path.is_dir() {
            "inode/directory".to_owned()
        } else {
            gio::content_type_guess(Some(&path), None).0.to_string()
        };
        let recommended: Vec<gio::AppInfo> = gio::AppInfo::all_for_type(&content_type)
            .into_iter()
            .filter(|app| app.should_show())
            .collect();

        let dialog = adw::Dialog::builder()
            .title("Open With")
            .content_width(380)
            .content_height(480)
            .build();
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .valign(gtk::Align::Start)
            .build();
        let toasts = self.toasts.clone();
        // Weak references: the rows and the button live inside the dialog,
        // and strong ones would keep it alive after it closes.
        let add_rows = {
            let list = list.downgrade();
            let dialog = dialog.downgrade();
            move |apps: &[gio::AppInfo]| {
                let Some(list) = list.upgrade() else {
                    return;
                };
                for app in apps {
                    let row = adw::ActionRow::builder()
                        .title(glib::markup_escape_text(&app.display_name()))
                        .activatable(true)
                        .build();
                    if let Some(icon) = app.icon() {
                        let image = gtk::Image::from_gicon(&icon);
                        image.set_pixel_size(32);
                        row.add_prefix(&image);
                    }
                    let (app, file, dialog, toasts) =
                        (app.clone(), file.clone(), dialog.clone(), toasts.clone());
                    row.connect_activated(move |_| {
                        if let Some(dialog) = dialog.upgrade() {
                            dialog.close();
                        }
                        if let Err(error) =
                            app.launch(std::slice::from_ref(&file), None::<&gio::AppLaunchContext>)
                        {
                            toasts.add_toast(adw::Toast::new(&format!("Couldn't open: {error}")));
                        }
                    });
                    list.append(&row);
                }
            }
        };
        add_rows(&recommended);

        // "Show all apps" adds the rest of the installed ones.
        let more = gtk::Button::builder()
            .label("Show All Apps")
            .halign(gtk::Align::Center)
            .margin_bottom(12)
            .css_classes(["pill"])
            .visible(true)
            .build();
        more.connect_clicked(move |button| {
            let rest: Vec<gio::AppInfo> = gio::AppInfo::all()
                .into_iter()
                .filter(|app| app.should_show())
                .filter(|app| !recommended.iter().any(|r| r.id() == app.id()))
                .collect();
            add_rows(&rest);
            button.set_visible(false);
        });
        let page = gtk::Box::new(gtk::Orientation::Vertical, 0);
        page.append(&list);
        page.append(&more);
        let scroller = gtk::ScrolledWindow::builder()
            .child(&page)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .build();
        let view = adw::ToolbarView::new();
        view.add_top_bar(&adw::HeaderBar::new());
        view.set_content(Some(&scroller));
        dialog.set_child(Some(&view));
        dialog.present(Some(&self.window));
    }

    fn show_context_menu(self: &Rc<Self>, widget: &gtk::Widget, x: f64, y: f64) {
        let menu = match self.selection.selection().size() {
            0 => {
                let new = gio::Menu::new();
                new.append_item(&menu_item(
                    "New Folder…",
                    "win.new-folder",
                    "<Shift><Control>n",
                ));
                let paste = gio::Menu::new();
                paste.append_item(&menu_item("Paste", "win.paste", "<Control>v"));
                let menu = gio::Menu::new();
                menu.append_section(None, &new);
                menu.append_section(None, &paste);
                menu.append_section(None, &properties_section());
                menu
            }
            1 => {
                let folder = grid::selected(self.selection.upcast_ref())
                    .next()
                    .filter(|item| item.entry().kind == Kind::Folder)
                    .map(|item| item.entry().path.clone());
                item_menu(folder.as_deref(), true)
            }
            _ => item_menu(None, false),
        };
        self.popup_menu(&menu, widget, x, y);
    }

    /// Opens `menu` at the point (`x`, `y`) in `widget`.
    fn popup_menu(&self, menu: &gio::Menu, widget: &gtk::Widget, x: f64, y: f64) {
        let popover = gtk::PopoverMenu::from_model(Some(menu));
        popover.set_parent(&self.content);
        popover.set_has_arrow(false);
        popover.set_halign(gtk::Align::Start);
        let point = widget
            .compute_point(&self.content, &graphene::Point::new(x as f32, y as f32))
            .unwrap_or_else(|| graphene::Point::new(x as f32, y as f32));
        popover.set_pointing_to(Some(&gdk::Rectangle::new(
            point.x() as i32,
            point.y() as i32,
            1,
            1,
        )));
        // Unparent later: the chosen item's action runs after "closed".
        popover.connect_closed(|popover| {
            let popover = popover.clone();
            glib::idle_add_local_once(move || popover.unparent());
        });
        popover.popup();
    }

    fn copy_selection(&self, cut: bool) {
        self.copy_paths(self.selected_paths(), cut);
    }

    /// Cuts or copies a folder from the tree; Home, the drives and Computer stay put.
    fn copy_folder(&self, folder: PathBuf, cut: bool) {
        if !self.tree.is_root(&folder) {
            self.copy_paths(vec![folder], cut);
        }
    }

    /// Puts files on the clipboard, for us and for Files.
    fn copy_paths(&self, paths: Vec<PathBuf>, cut: bool) {
        if paths.is_empty() {
            return;
        }
        let files: Vec<gio::File> = paths.iter().map(gio::File::for_path).collect();
        let uris: Vec<String> = files.iter().map(|f| f.uri().to_string()).collect();
        let copied = format!("{}\n{}", if cut { "cut" } else { "copy" }, uris.join("\n"));
        let provider = gdk::ContentProvider::new_union(&[
            gdk::ContentProvider::for_value(&gdk::FileList::from_array(&files).to_value()),
            gdk::ContentProvider::for_bytes(
                COPIED_FILES,
                &glib::Bytes::from_owned(copied.into_bytes()),
            ),
        ]);
        if self.window.clipboard().set_content(Some(&provider)).is_ok() {
            self.clipboard.replace(Some((paths, cut)));
        }
    }

    /// Pastes files from the clipboard into this folder.
    fn paste(self: &Rc<Self>) {
        let Some(folder) = self.current.borrow().clone() else {
            return;
        };
        self.paste_into(folder);
    }

    /// Pastes files from the clipboard (ours or another app's) into `folder`.
    fn paste_into(self: &Rc<Self>, folder: PathBuf) {
        let clipboard = self.window.clipboard();
        let ours = self.clipboard.borrow().clone();
        if clipboard.is_local()
            && let Some((paths, cut)) = ours
        {
            self.paste_paths(paths, cut, folder);
            return;
        }
        if clipboard.formats().contain_mime_type(COPIED_FILES) {
            // Says "cut" or "copy", then one URI per line.
            clipboard.read_async(
                &[COPIED_FILES],
                glib::Priority::DEFAULT,
                None::<&gio::Cancellable>,
                glib::clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |result| {
                        let Ok((stream, _)) = result else {
                            return;
                        };
                        let buffer = gio::MemoryOutputStream::new_resizable();
                        buffer.clone().splice_async(
                            &stream,
                            gio::OutputStreamSpliceFlags::CLOSE_SOURCE
                                | gio::OutputStreamSpliceFlags::CLOSE_TARGET,
                            glib::Priority::DEFAULT,
                            None::<&gio::Cancellable>,
                            move |result| {
                                if result.is_err() {
                                    return;
                                }
                                let bytes = buffer.steal_as_bytes();
                                let text = String::from_utf8_lossy(&bytes);
                                let mut lines = text.lines();
                                let cut = lines.next().map(str::trim) == Some("cut");
                                let paths = lines
                                    .filter_map(|uri| gio::File::for_uri(uri.trim()).path())
                                    .collect();
                                this.paste_paths(paths, cut, folder);
                            },
                        );
                    }
                ),
            );
        } else {
            clipboard.read_value_async(
                gdk::FileList::static_type(),
                glib::Priority::DEFAULT,
                None::<&gio::Cancellable>,
                glib::clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |result| {
                        let Some(list) = result.ok().and_then(|v| v.get::<gdk::FileList>().ok())
                        else {
                            return;
                        };
                        let paths = list.files().iter().filter_map(|f| f.path()).collect();
                        this.paste_paths(paths, false, folder);
                    }
                ),
            );
        }
    }

    fn paste_paths(self: &Rc<Self>, paths: Vec<PathBuf>, cut: bool, folder: PathBuf) {
        if paths.is_empty() {
            return;
        }
        if cut {
            // A cut is used up by pasting it, as in Files.
            self.window
                .clipboard()
                .set_content(None::<&gdk::ContentProvider>)
                .ok();
            self.clipboard.replace(None);
            self.run(Op::Move(paths, folder), Job::Move);
        } else {
            self.run(Op::Copy(paths, folder), Job::Copy);
        }
    }

    fn rename_selected(self: &Rc<Self>) {
        let items: Vec<FileItem> = grid::selected(self.selection.upcast_ref()).collect();
        let [item] = items.as_slice() else {
            return;
        };
        let entry = item.entry();
        self.rename_dialog(
            entry.path.clone(),
            entry.name.clone(),
            entry.kind == Kind::Folder,
        );
    }

    /// Renames a folder picked in the tree (not Home, drives or Computer).
    fn rename_folder(self: &Rc<Self>, folder: PathBuf) {
        if self.tree.is_root(&folder) {
            return;
        }
        let Some(name) = folder.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            return;
        };
        self.rename_dialog(folder, name, true);
    }

    fn rename_dialog(self: &Rc<Self>, path: PathBuf, name: String, is_folder: bool) {
        let field = gtk::Entry::builder()
            .text(&name)
            .activates_default(true)
            .build();
        let dialog = adw::AlertDialog::builder()
            .heading("Rename")
            .extra_child(&field)
            .default_response("rename")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("rename", "Rename")]);
        dialog.set_response_appearance("rename", adw::ResponseAppearance::Suggested);
        dialog.set_response_enabled("rename", false);
        field.connect_changed(glib::clone!(
            #[weak]
            dialog,
            #[strong]
            name,
            move |field| dialog.set_response_enabled("rename", valid_name(&field.text(), &name))
        ));
        dialog.connect_response(
            Some("rename"),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                #[weak]
                field,
                move |_, _| this.run(Op::Rename(path.clone(), field.text().into()), Job::Rename)
            ),
        );
        dialog.present(Some(&self.window));

        // Select the name without its extension, as file managers do.
        let stem = match name.rfind('.') {
            Some(dot) if dot > 0 && !is_folder => name[..dot].chars().count(),
            _ => name.chars().count(),
        };
        // GTK selects all text when the field gets focus, which happens as the
        // dialog appears; narrow the selection right after that.
        if let Some(text) = field.delegate() {
            let handler = Rc::new(Cell::new(None));
            let id = text.connect_has_focus_notify(glib::clone!(
                #[strong]
                handler,
                #[weak]
                field,
                move |text| {
                    if !text.has_focus() {
                        return;
                    }
                    glib::idle_add_local_once(move || field.select_region(0, stem as i32));
                    if let Some(id) = handler.take() {
                        text.disconnect(id);
                    }
                }
            ));
            handler.set(Some(id));
        }
    }

    /// Asks for a name and creates the folder in `folder`. Names in the open
    /// folder are known without touching the drive, so a taken one is
    /// refused as you type; elsewhere it gets " (2)", as a paste would.
    fn new_folder(self: &Rc<Self>, folder: PathBuf) {
        let taken: HashSet<String> = if self.current.borrow().as_ref() == Some(&folder) {
            self.store
                .iter::<FileItem>()
                .flatten()
                .map(|item| item.entry().name.clone())
                .collect()
        } else {
            HashSet::new()
        };
        let place = format!("In “{}”", display_name(&folder));
        let field = gtk::Entry::builder()
            .text(free_name("New Folder", &taken))
            .activates_default(true)
            .build();
        let dialog = adw::AlertDialog::builder()
            .heading("New Folder")
            .body(&place)
            .extra_child(&field)
            .default_response("create")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("create", "Create")]);
        dialog.set_response_appearance("create", adw::ResponseAppearance::Suggested);
        field.connect_changed(glib::clone!(
            #[weak]
            dialog,
            move |field| {
                let name = field.text();
                let exists = taken.contains(name.as_str());
                if exists {
                    dialog.set_body(&format!("“{name}” already exists"));
                } else {
                    dialog.set_body(&place);
                }
                dialog.set_response_enabled("create", valid_name(&name, "") && !exists);
            }
        ));
        dialog.connect_response(
            Some("create"),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                #[weak]
                field,
                move |_, _| {
                    let op = Op::NewFolder(folder.clone(), field.text().into());
                    this.run(op, Job::NewFolder);
                }
            ),
        );
        dialog.present(Some(&self.window));
    }

    fn confirm_delete(self: &Rc<Self>, paths: Vec<PathBuf>, no_trash: bool) {
        let heading = match paths.as_slice() {
            [one] => format!(
                "Delete “{}” permanently?",
                one.file_name().unwrap_or_default().to_string_lossy()
            ),
            many => format!("Delete {} items permanently?", many.len()),
        };
        let body = if no_trash {
            "This drive has no Trash, so they can't be restored."
        } else {
            "They can't be restored."
        };
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .body(body)
            .default_response("cancel")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("delete", "Delete")]);
        dialog.set_response_appearance("delete", adw::ResponseAppearance::Destructive);
        dialog.connect_response(
            Some("delete"),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, _| this.run(Op::Delete(paths.clone()), Job::Delete)
            ),
        );
        // Over the viewer when Delete was pressed there.
        dialog.present(Some(&self.front()));
    }

    /// Asks, then moves a folder picked in the tree to the Trash (with Undo).
    /// Home, the drives and Computer stay put. A drive without a Trash asks
    /// again before deleting it for good.
    fn confirm_trash_folder(self: &Rc<Self>, folder: PathBuf) {
        if self.tree.is_root(&folder) {
            return;
        }
        let dialog = adw::AlertDialog::builder()
            .heading(format!("Move “{}” to the Trash?", display_name(&folder)))
            .body("The folder and everything in it can be restored from the Trash.")
            .default_response("cancel")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("trash", "Move to Trash")]);
        dialog.set_response_appearance("trash", adw::ResponseAppearance::Destructive);
        dialog.connect_response(
            Some("trash"),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, _| this.run(Op::Trash(vec![folder.clone()]), Job::Trash)
            ),
        );
        dialog.present(Some(&self.window));
    }

    /// Moves files to the Trash (with Undo), e.g. from the fullscreen viewer.
    pub(super) fn trash(self: &Rc<Self>, paths: Vec<PathBuf>) {
        if !paths.is_empty() {
            self.run(Op::Trash(paths), Job::Trash);
        }
    }

    /// Runs a file operation, showing progress and updating the grid in place.
    fn run(self: &Rc<Self>, op: Op, job: Job) {
        let verb = op.verb();
        // Pasting elsewhere (a tree folder or folder tile) changes nothing in
        // view, so the toast says where the files went.
        let into = match &op {
            Op::Copy(_, dir) | Op::Move(_, dir) if self.current.borrow().as_ref() != Some(dir) => {
                format!(" into “{}”", display_name(dir))
            }
            Op::NewFolder(dir, _) if self.current.borrow().as_ref() != Some(dir) => {
                format!(" in “{}”", display_name(dir))
            }
            _ => String::new(),
        };
        let (reports, cancel) = fileops::start(op);
        // Copies, moves and deletions show in the status bar and can be cancelled.
        let transfer = match job {
            Job::Copy | Job::Move | Job::Trash | Job::Delete => {
                Some(self.transfers.add(verb, cancel))
            }
            Job::Rename | Job::NewFolder | Job::Restore => None,
        };
        let weak = Rc::downgrade(self);
        self.ops_running.set(self.ops_running.get() + 1);
        let running = OpRunning(weak.clone());
        glib::spawn_future_local(async move {
            let _running = running;
            let mut pending = Pending::default();
            let mut gone: Vec<PathBuf> = Vec::new();
            let mut new_folders: Vec<PathBuf> = Vec::new();
            let mut failures: Vec<(PathBuf, String)> = Vec::new();
            let mut last_flush = Instant::now();
            // Where the open folder went, if it (or a folder it is in) moved.
            let mut follow: Option<PathBuf> = None;
            let progress = |this: &Window, update: &dyn Fn(&mut transfer::Progress)| {
                if let Some(transfer) = &transfer {
                    update(&mut transfer.progress.borrow_mut());
                    this.transfers.refresh(false);
                }
            };
            while let Ok(report) = reports.recv().await {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                match report {
                    Report::Progress { done, total, name } => {
                        if last_flush.elapsed() > Duration::from_millis(200) {
                            this.apply(&mut pending);
                            last_flush = Instant::now();
                        }
                        progress(&this, &|p| p.item(done, total, name.clone()));
                    }
                    Report::Preparing { files, bytes } => {
                        progress(&this, &|p| p.preparing(files, bytes));
                    }
                    Report::Totals { files, bytes } => {
                        progress(&this, &|p| p.totals(files, bytes, Instant::now()));
                    }
                    Report::Copied { files, bytes } => {
                        progress(&this, &|p| p.copied(files, bytes, Instant::now()));
                    }
                    Report::Added(entry) => {
                        if entry.kind == Kind::Folder {
                            new_folders.push(entry.path.clone());
                        }
                        pending
                            .first_added
                            .get_or_insert_with(|| entry.name.clone());
                        pending.added.push(entry);
                    }
                    Report::Removed(path) => {
                        gone.push(path.clone());
                        pending.removed.insert(path);
                    }
                    Report::Moved { from, to } => {
                        this.thumbnailer.file_moved(&from, &to);
                        if let Some(rest) = this
                            .current
                            .borrow()
                            .as_deref()
                            .and_then(|current| current.strip_prefix(&from).ok())
                        {
                            follow = Some(if rest.as_os_str().is_empty() {
                                to.clone()
                            } else {
                                to.join(rest)
                            });
                        }
                    }
                    Report::Failed { path, error } => failures.push((path, error)),
                    Report::NoTrash(paths) => {
                        // Unless the window is closing: then nothing more is asked.
                        if !this.quitting.get() {
                            this.confirm_delete(paths, true);
                        }
                    }
                    Report::Done {
                        succeeded,
                        cancelled,
                    } => {
                        if let Some(transfer) = &transfer {
                            this.transfers.remove(transfer);
                        }
                        this.apply(&mut pending);
                        this.tree.update_folders(&new_folders, &gone);
                        // The open folder (or one it was in) went to the Trash or
                        // was deleted: show the folder it was in.
                        if follow.is_none() {
                            let current = this.current.borrow().clone();
                            follow = current.and_then(|current| {
                                gone.iter()
                                    .find(|path| current.starts_with(path))
                                    .and_then(|path| path.parent())
                                    .map(Path::to_path_buf)
                            });
                        }
                        let outcome = Outcome {
                            job,
                            succeeded,
                            cancelled,
                        };
                        this.finish(outcome, &into, gone, &failures, &pending);
                        if let Some(folder) = follow {
                            this.navigate(folder, true);
                        }
                        // Quitting waited for the transfers to stop.
                        if this.quitting.get() && !this.transfers.is_busy() {
                            this.window.close();
                        }
                        return;
                    }
                }
            }
        });
    }

    /// Whether closing the window has to wait: files are being copied,
    /// moved or deleted, so it asks whether to cancel that and quit. Asked
    /// again while cancelling, it lets the window close.
    pub(super) fn hold_close(self: &Rc<Self>) -> bool {
        if !self.transfers.is_busy() || self.quitting.get() {
            return false;
        }
        let Some((verb, status)) = self.transfers.summary() else {
            return false;
        };
        let (heading, kept) = match verb {
            "Copying" => (
                "File Transfer in Progress",
                "Quitting cancels it. What is copied already is kept; the item \
                 being copied is removed from the destination.",
            ),
            "Moving" => (
                "File Transfer in Progress",
                "Quitting cancels it. What is moved already stays moved; the \
                 item being moved stays where it was.",
            ),
            "Moving to Trash" => (
                "Moving Files to the Trash",
                "Quitting stops it. What is in the Trash already stays there.",
            ),
            _ => (
                "Deleting Files",
                "Quitting stops it. What is deleted already stays deleted.",
            ),
        };
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .body(format!("{status}\n\n{kept}"))
            .default_response("keep")
            .close_response("keep")
            .build();
        let quit = if matches!(verb, "Copying" | "Moving") {
            "Cancel Transfer and Quit"
        } else {
            "Stop and Quit"
        };
        dialog.add_responses(&[("keep", "Don't Quit"), ("quit", quit)]);
        dialog.set_response_appearance("quit", adw::ResponseAppearance::Destructive);
        dialog.connect_response(
            Some("quit"),
            glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, _| {
                    this.quitting.set(true);
                    if this.transfers.is_busy() {
                        // The window closes when the last one has stopped.
                        this.transfers.cancel_all();
                    } else {
                        this.window.close();
                    }
                }
            ),
        );
        dialog.present(Some(&self.front()));
        true
    }

    /// Applies a job's additions and removals to the grid.
    fn apply(&self, pending: &mut Pending) {
        if !pending.removed.is_empty() {
            if pending.gap.is_none() {
                pending.gap = (0..self.selection.n_items()).find(|&position| {
                    self.selection
                        .item(position)
                        .and_downcast::<FileItem>()
                        .is_some_and(|item| pending.removed.contains(&item.entry().path))
                });
            }
            self.remove_where(|item| pending.removed.contains(&item.entry().path), true);
            pending.removed.clear();
        }

        let folder = self.current.borrow().clone();
        let show_hidden = self.show_hidden.get();
        let mut entries: Vec<scan::Entry> = pending
            .added
            .drain(..)
            .filter(|e| e.path.parent() == folder.as_deref())
            .filter(|e| show_hidden || !scan::is_hidden(&e.name))
            .collect();
        if !entries.is_empty() {
            let present: HashSet<PathBuf> = self
                .store
                .iter::<FileItem>()
                .flatten()
                .map(|item| item.entry().path.clone())
                .collect();
            entries.retain(|e| !present.contains(&e.path));
            self.tally(&entries, false);
            let items: Vec<FileItem> = entries.into_iter().map(FileItem::new).collect();
            self.thumbnailer.register(&items);
            // Dimensions and dates for the status bar and metadata sorts.
            self.thumbnailer.want_metadata(&items);
            pending.new_ids.extend(items.iter().map(FileItem::id));
            self.store.extend_from_slice(&items);
        }
        self.update_count_status();
        self.update_empty();
    }

    fn finish(
        self: &Rc<Self>,
        outcome: Outcome,
        into: &str,
        gone: Vec<PathBuf>,
        failures: &[(PathBuf, String)],
        pending: &Pending,
    ) {
        let Outcome {
            job,
            succeeded,
            cancelled,
        } = outcome;
        self.update_count_status();
        // Select what was pasted, renamed or restored; after a removal,
        // move on to the next item.
        let n = self.selection.n_items();
        if !pending.new_ids.is_empty() {
            self.selection.unselect_all();
            let mut first = None;
            for position in 0..n {
                let Some(item) = self.selection.item(position).and_downcast::<FileItem>() else {
                    continue;
                };
                if pending.new_ids.contains(&item.id()) {
                    self.selection.select_item(position, false);
                    first.get_or_insert(position);
                }
            }
            if let Some(position) = first {
                self.grid
                    .view
                    .scroll_to(position, gtk::ListScrollFlags::FOCUS, None);
            }
        } else if let Some(gap) = pending.gap
            && n > 0
        {
            let position = gap.min(n - 1);
            self.grid.view.scroll_to(
                position,
                gtk::ListScrollFlags::SELECT | gtk::ListScrollFlags::FOCUS,
                None,
            );
        }

        let items = |n: usize| {
            if n == 1 {
                "1 item".to_owned()
            } else {
                format!("{n} items")
            }
        };
        // One item trashed (a folder from the tree, say) is named.
        let trashed = match gone.as_slice() {
            [one] => format!("“{}”", display_name(one)),
            _ => items(succeeded),
        };
        let message = match job {
            Job::Copy if cancelled && succeeded == 0 => "Copying cancelled".to_owned(),
            Job::Copy if cancelled => {
                format!("Copying cancelled: pasted {}{into}", items(succeeded))
            }
            Job::Move if cancelled && succeeded == 0 => "Moving cancelled".to_owned(),
            Job::Move if cancelled => format!("Moving cancelled: moved {}{into}", items(succeeded)),
            Job::Trash if cancelled && succeeded == 0 => "Moving to Trash stopped".to_owned(),
            Job::Trash if cancelled => format!("Stopped: moved {trashed} to Trash"),
            Job::Delete if cancelled && succeeded == 0 => "Deleting stopped".to_owned(),
            Job::Delete if cancelled => format!("Stopped: deleted {}", items(succeeded)),
            Job::Copy => format!("Pasted {}{into}", items(succeeded)),
            Job::Move => format!("Moved {}{into}", items(succeeded)),
            Job::Trash => format!("Moved {trashed} to Trash"),
            Job::Delete => format!("Deleted {}", items(succeeded)),
            Job::Restore => format!("Restored {}", items(succeeded)),
            Job::Rename => String::new(),
            // In view (and selected) when made in the open folder.
            Job::NewFolder if into.is_empty() => String::new(),
            Job::NewFolder => format!(
                "Created “{}”{into}",
                pending.first_added.as_deref().unwrap_or_default()
            ),
        };
        if (succeeded > 0 || cancelled) && !message.is_empty() && !self.quitting.get() {
            let toast = adw::Toast::new(&message);
            if job == Job::Trash && !gone.is_empty() {
                toast.set_button_label(Some("Undo"));
                toast.connect_button_clicked(glib::clone!(
                    #[weak(rename_to = this)]
                    self,
                    move |_| this.run(Op::Restore(gone.clone()), Job::Restore)
                ));
            }
            self.toast(toast);
        }
        if let Some((path, error)) = failures.first() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let more = match failures.len() {
                1 => String::new(),
                n => format!(" (and {} more)", n - 1),
            };
            let toast = adw::Toast::builder()
                .title(format!("Couldn't handle “{name}”: {error}{more}"))
                .timeout(8)
                .build();
            self.toast(toast);
        }
    }
}

/// How a job ended.
struct Outcome {
    job: Job,
    succeeded: usize,
    cancelled: bool,
}

/// Counts a file operation as running until it is dropped. The folder
/// watch waits meanwhile: the operation updates the grid itself, and the
/// watch then finds those paths as they are.
struct OpRunning(Weak<Window>);

impl Drop for OpRunning {
    fn drop(&mut self) {
        if let Some(window) = self.0.upgrade() {
            window
                .ops_running
                .set(window.ops_running.get().saturating_sub(1));
            window.check_changed();
        }
    }
}

fn shortcuts(bindings: &[(&str, &str)]) -> gtk::ShortcutController {
    let controller = gtk::ShortcutController::new();
    for (trigger, action) in bindings {
        controller.add_shortcut(gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string(trigger),
            Some(gtk::NamedAction::new(action)),
        ));
    }
    controller
}

/// The menu for selected tiles; `folder` when it is a single folder.
fn item_menu(folder: Option<&Path>, single: bool) -> gio::Menu {
    let edit = gio::Menu::new();
    edit.append_item(&menu_item("Cut", "win.cut", "<Control>x"));
    edit.append_item(&menu_item("Copy", "win.copy", "<Control>c"));
    edit.append_item(&menu_item("Paste", "win.paste", "<Control>v"));
    if let Some(folder) = folder {
        edit.append_item(&folder_item("Paste Into Folder", "win.paste-into", folder));
    }
    let file = gio::Menu::new();
    if single {
        file.append_item(&gio::MenuItem::new(
            Some("Open With…"),
            Some("win.open-with"),
        ));
    }
    file.append_item(&menu_item("Rename…", "win.rename", "F2"));
    let trash = gio::Menu::new();
    trash.append_item(&menu_item("Move to Trash", "win.trash", "Delete"));
    let menu = gio::Menu::new();
    menu.append_section(None, &edit);
    menu.append_section(None, &file);
    menu.append_section(None, &trash);
    menu.append_section(None, &properties_section());
    menu
}

/// Properties of the selection, or of the open folder when nothing is selected.
fn properties_section() -> gio::Menu {
    let menu = gio::Menu::new();
    menu.append_item(&menu_item("Properties", "win.properties", "<Alt>Return"));
    menu
}

/// A menu item running `action` on `folder`.
fn folder_item(label: &str, action: &str, folder: &Path) -> gio::MenuItem {
    let item = gio::MenuItem::new(Some(label), None);
    item.set_action_and_target_value(Some(action), Some(&folder.to_variant()));
    item
}

/// A menu item showing its (grid-local) shortcut.
fn menu_item(label: &str, action: &str, accel: &str) -> gio::MenuItem {
    let item = gio::MenuItem::new(Some(label), Some(action));
    item.set_attribute_value("accel", Some(&accel.to_variant()));
    item
}

/// `base`, or "base (2)" and so on if `taken` has it.
fn free_name(base: &str, taken: &HashSet<String>) -> String {
    (1..)
        .map(|n| match n {
            1 => base.to_owned(),
            n => format!("{base} ({n})"),
        })
        .find(|name| !taken.contains(name))
        .expect("some numbered name is free")
}

fn valid_name(name: &str, old: &str) -> bool {
    !name.is_empty() && name != old && name != "." && name != ".." && !name.contains(['/', '\0'])
}

#[cfg(test)]
mod tests {
    use super::{free_name, valid_name};

    #[test]
    fn rename_validation() {
        assert!(valid_name("new.jpg", "old.jpg"));
        assert!(!valid_name("old.jpg", "old.jpg"));
        assert!(!valid_name("", "old.jpg"));
        assert!(!valid_name("a/b.jpg", "old.jpg"));
        assert!(!valid_name("..", "old.jpg"));
    }

    #[test]
    fn new_folder_names() {
        let taken = ["New Folder", "New Folder (2)"].map(String::from).into();
        assert_eq!(free_name("New Folder", &taken), "New Folder (3)");
        assert_eq!(free_name("New Folder", &Default::default()), "New Folder");
    }
}
