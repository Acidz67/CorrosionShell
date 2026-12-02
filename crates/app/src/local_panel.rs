//! Local file browser: the left side of a transfer tab.
//!
//! Lists a folder on this computer with a [`gtk::DirectoryList`], which
//! watches the folder, so finished downloads show up on their own. Rows can
//! be dragged onto the remote side to upload them, and remote rows dropped
//! here are downloaded into the folder shown.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gtk::{gdk, gio, glib};

use crate::file_panel::{self, RemoteDrag};

const ATTRIBUTES: &str = "standard::name,standard::display-name,standard::type,\
standard::size,standard::is-hidden,standard::is-backup,standard::symbolic-icon,\
time::modified";

type UploadFn = Box<dyn Fn(Vec<PathBuf>)>;

pub struct LocalPanel {
    root: adw::ToastOverlay,
    actions: gio::SimpleActionGroup,
    path_entry: gtk::Entry,
    dir_list: gtk::DirectoryList,
    filter: gtk::CustomFilter,
    model: gtk::FilterListModel,
    selection: gtk::MultiSelection,
    stack: gtk::Stack,
    placeholder: adw::StatusPage,
    cwd: RefCell<PathBuf>,
    show_hidden: Rc<Cell<bool>>,
    /// Sends paths to the remote side ("Upload" in the menu).
    upload: RefCell<Option<UploadFn>>,
}

impl LocalPanel {
    pub fn new() -> Rc<Self> {
        let dir_list = gtk::DirectoryList::new(Some(ATTRIBUTES), None::<&gio::File>);
        dir_list.set_monitored(true);

        let show_hidden = Rc::new(Cell::new(false));
        let sh = show_hidden.clone();
        let filter = gtk::CustomFilter::new(move |obj| {
            let Some(info) = obj.downcast_ref::<gio::FileInfo>() else {
                return false;
            };
            sh.get() || !(info.is_hidden() || info.is_backup())
        });
        let filtered = gtk::FilterListModel::new(Some(dir_list.clone()), Some(filter.clone()));
        let sorter = gtk::CustomSorter::new(|a, b| {
            let (Some(a), Some(b)) = (
                a.downcast_ref::<gio::FileInfo>(),
                b.downcast_ref::<gio::FileInfo>(),
            ) else {
                return gtk::Ordering::Equal;
            };
            let a_dir = a.file_type() != gio::FileType::Directory;
            let b_dir = b.file_type() != gio::FileType::Directory;
            a_dir
                .cmp(&b_dir)
                .then_with(|| {
                    a.display_name()
                        .to_lowercase()
                        .cmp(&b.display_name().to_lowercase())
                })
                .into()
        });
        let model = gtk::SortListModel::new(Some(filtered.clone()), Some(sorter));
        let selection = gtk::MultiSelection::new(Some(model));
        let list = gtk::ListView::builder()
            .model(&selection)
            .css_classes(["navigation-sidebar"])
            .build();

        let path_entry = gtk::Entry::builder()
            .hexpand(true)
            .placeholder_text("Local path")
            .build();

        let placeholder = adw::StatusPage::builder()
            .icon_name("folder-symbolic")
            .title("Empty folder")
            .build();
        let stack = gtk::Stack::new();
        stack.add_named(
            &gtk::ScrolledWindow::builder()
                .child(&list)
                .vexpand(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .build(),
            Some("list"),
        );
        stack.add_named(&placeholder, Some("placeholder"));

        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&toolbar());
        let path_row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        path_row.set_margin_start(6);
        path_row.set_margin_end(6);
        path_row.set_margin_bottom(6);
        path_row.append(&path_entry);
        content.append(&path_row);
        content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        content.append(&stack);

        let root = adw::ToastOverlay::new();
        root.set_child(Some(&content));

        let panel = Rc::new(LocalPanel {
            root,
            actions: gio::SimpleActionGroup::new(),
            path_entry: path_entry.clone(),
            dir_list: dir_list.clone(),
            filter,
            model: filtered.clone(),
            selection,
            stack,
            placeholder,
            cwd: RefCell::new(PathBuf::new()),
            show_hidden,
            upload: RefCell::default(),
        });

        list.set_factory(Some(&row_factory(Rc::downgrade(&panel))));
        panel.install_actions();

        let weak = Rc::downgrade(&panel);
        list.connect_activate(move |_, pos| {
            if let Some(p) = weak.upgrade()
                && let Some(info) = p.info(pos)
            {
                p.activate(&info);
            }
        });

        let weak = Rc::downgrade(&panel);
        path_entry.connect_activate(move |e| {
            if let Some(p) = weak.upgrade() {
                let text = e.text().trim().to_owned();
                if !text.is_empty() {
                    p.navigate(expand_tilde(&text));
                }
            }
        });

        // Empty-folder placeholder and listing errors.
        let weak = Rc::downgrade(&panel);
        filtered.connect_items_changed(move |_, _, _, _| {
            if let Some(p) = weak.upgrade() {
                p.update_placeholder();
            }
        });
        let weak = Rc::downgrade(&panel);
        dir_list.connect_loading_notify(move |_| {
            if let Some(p) = weak.upgrade() {
                p.update_placeholder();
            }
        });
        let weak = Rc::downgrade(&panel);
        dir_list.connect_error_notify(move |l| {
            if let (Some(p), Some(e)) = (weak.upgrade(), l.error()) {
                p.toast(&format!("Cannot list this folder: {}", e.message()));
            }
        });

        let keys = gtk::ShortcutController::new();
        for (trigger, action) in [
            ("Delete", "local.trash"),
            ("F2", "local.rename"),
            ("BackSpace", "local.up"),
            ("<Alt>Up", "local.up"),
            ("F5", "local.refresh"),
            ("<Control>h", "local.show-hidden"),
        ] {
            keys.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(gtk::NamedAction::new(action)),
            ));
        }
        panel.root.add_controller(keys);

        // Remote rows dropped here are downloaded into this folder.
        let drop = gtk::DropTarget::new(glib::BoxedAnyObject::static_type(), gdk::DragAction::COPY);
        let weak = Rc::downgrade(&panel);
        drop.connect_drop(move |_, value, _, _| {
            let Some(p) = weak.upgrade() else {
                return false;
            };
            let Ok(obj) = value.get::<glib::BoxedAnyObject>() else {
                return false;
            };
            let Ok(drag) = obj.try_borrow::<RemoteDrag>() else {
                return false;
            };
            drag.download_into(p.cwd())
        });
        panel.root.add_controller(drop);

        panel.navigate(glib::home_dir());
        panel
    }

    pub fn widget(&self) -> &adw::ToastOverlay {
        &self.root
    }

    /// The folder being shown.
    pub fn cwd(&self) -> PathBuf {
        self.cwd.borrow().clone()
    }

    /// "Upload" sends the selection to `f`.
    pub fn connect_upload(&self, f: impl Fn(Vec<PathBuf>) + 'static) {
        self.upload.replace(Some(Box::new(f)));
    }

    /// Paths of the selected rows.
    pub fn selected_paths(&self) -> Vec<PathBuf> {
        let cwd = self.cwd();
        let set = self.selection.selection();
        (0..set.size())
            .filter_map(|i| self.selection.item(set.nth(i as u32)))
            .filter_map(|o| o.downcast::<gio::FileInfo>().ok())
            .map(|info| cwd.join(info.name()))
            .collect()
    }

    pub fn grab_focus(&self) {
        self.stack.child_focus(gtk::DirectionType::TabForward);
    }

    pub fn navigate(&self, path: PathBuf) {
        if !path.is_dir() {
            self.toast(&format!("{} is not a folder", path.display()));
            self.path_entry
                .set_text(&self.cwd.borrow().display().to_string());
            return;
        }
        self.path_entry.set_text(&path.display().to_string());
        self.selection.unselect_all();
        self.dir_list.set_file(Some(&gio::File::for_path(&path)));
        self.cwd.replace(path);
    }

    pub fn refresh(&self) {
        // Re-enumerate; the monitor normally keeps it current anyway.
        let file = self.dir_list.file();
        self.dir_list.set_file(None::<&gio::File>);
        self.dir_list.set_file(file.as_ref());
    }

    fn update_placeholder(&self) {
        if self.model.n_items() == 0 && !self.dir_list.is_loading() {
            self.placeholder.set_description(
                (!self.show_hidden.get()).then_some("Hidden files are not shown (Ctrl+H)"),
            );
            self.stack.set_visible_child_name("placeholder");
        } else {
            self.stack.set_visible_child_name("list");
        }
    }

    fn toast(&self, text: &str) {
        self.root.add_toast(adw::Toast::new(text));
    }

    fn info(&self, pos: u32) -> Option<gio::FileInfo> {
        self.selection.item(pos).and_downcast::<gio::FileInfo>()
    }

    fn selected_infos(&self) -> Vec<gio::FileInfo> {
        let set = self.selection.selection();
        (0..set.size())
            .filter_map(|i| self.info(set.nth(i as u32)))
            .collect()
    }

    /// Double click / Enter: open folders, hand files to their default app.
    fn activate(&self, info: &gio::FileInfo) {
        let path = self.cwd().join(info.name());
        if path.is_dir() {
            self.navigate(path);
            return;
        }
        let launcher = gtk::FileLauncher::new(Some(&gio::File::for_path(&path)));
        let window = self.root.root().and_downcast::<gtk::Window>();
        let root = self.root.downgrade();
        launcher.launch(window.as_ref(), gio::Cancellable::NONE, move |r| {
            if let (Err(e), Some(root)) = (r, root.upgrade())
                && !e.matches(gtk::DialogError::Dismissed)
            {
                root.add_toast(adw::Toast::new(&format!("Cannot open: {}", e.message())));
            }
        });
    }

    fn install_actions(self: &Rc<Self>) {
        let group = &self.actions;
        let add = |name: &str, f: fn(&Rc<LocalPanel>)| {
            let action = gio::SimpleAction::new(name, None);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let Some(p) = weak.upgrade() {
                    f(&p);
                }
            });
            group.add_action(&action);
        };
        add("up", |p| {
            if let Some(parent) = p.cwd().parent() {
                p.navigate(parent.to_owned());
            }
        });
        add("home", |p| p.navigate(glib::home_dir()));
        add("refresh", |p| p.refresh());
        add("open", |p| {
            let sel = p.selected_infos();
            if let [one] = sel.as_slice() {
                p.activate(one);
            }
        });
        add("upload", |p| {
            let paths = p.selected_paths();
            if paths.is_empty() {
                p.toast("Select files to upload");
            } else if let Some(f) = p.upload.borrow().as_ref() {
                f(paths);
            }
        });
        add("copy-path", |p| {
            let paths: Vec<String> = p
                .selected_paths()
                .iter()
                .map(|p| file_panel::shell_quote(&p.display().to_string()))
                .collect();
            let text = if paths.is_empty() {
                p.cwd().display().to_string()
            } else {
                paths.join(" ")
            };
            p.root.clipboard().set_text(&text);
            p.toast("Path copied");
        });
        add("new-folder", |p| {
            let cwd = p.cwd();
            let weak = Rc::downgrade(p);
            file_panel::prompt_line(&p.root, "New folder", "_Create", "", None, move |name| {
                let Some(p) = weak.upgrade() else { return };
                if let Err(e) = std::fs::create_dir(cwd.join(&name)) {
                    p.toast(&format!("Cannot create {name}: {e}"));
                }
            });
        });
        add("rename", |p| {
            let sel = p.selected_infos();
            let [info] = sel.as_slice() else {
                p.toast("Select one item to rename");
                return;
            };
            let from = p.cwd().join(info.name());
            let name = info.display_name().to_string();
            let stem_len = match name.rfind('.') {
                Some(i) if i > 0 && info.file_type() != gio::FileType::Directory => {
                    name[..i].chars().count()
                }
                _ => name.chars().count(),
            };
            let weak = Rc::downgrade(p);
            file_panel::prompt_line(
                &p.root,
                &format!("Rename “{name}”"),
                "_Rename",
                &name.clone(),
                Some(stem_len as i32),
                move |new_name| {
                    let Some(p) = weak.upgrade() else { return };
                    if new_name == name || new_name.contains('/') {
                        return;
                    }
                    let to = from.with_file_name(&new_name);
                    if to.exists() {
                        p.toast(&format!("{new_name} already exists"));
                    } else if let Err(e) = std::fs::rename(&from, &to) {
                        p.toast(&format!("Cannot rename {name}: {e}"));
                    }
                },
            );
        });
        add("trash", |p| {
            let paths = p.selected_paths();
            let mut failed = None;
            for path in &paths {
                if let Err(e) = gio::File::for_path(path).trash(gio::Cancellable::NONE) {
                    failed = Some(format!(
                        "Cannot move {} to the trash: {}",
                        file_name(path),
                        e.message()
                    ));
                }
            }
            match failed {
                Some(msg) => p.toast(&msg),
                None if paths.len() == 1 => {
                    p.toast(&format!("{} moved to the trash", file_name(&paths[0])))
                }
                None if !paths.is_empty() => {
                    p.toast(&format!("{} items moved to the trash", paths.len()))
                }
                None => {}
            }
        });

        let hidden = gio::SimpleAction::new_stateful("show-hidden", None, &false.to_variant());
        let weak = Rc::downgrade(self);
        hidden.connect_activate(move |a, _| {
            let Some(p) = weak.upgrade() else { return };
            let on = !p.show_hidden.get();
            p.show_hidden.set(on);
            a.set_state(&on.to_variant());
            p.filter.changed(gtk::FilterChange::Different);
            p.update_placeholder();
        });
        group.add_action(&hidden);

        self.root.insert_action_group("local", Some(group));
    }
}

fn toolbar() -> gtk::Box {
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    bar.set_margin_start(6);
    bar.set_margin_end(6);
    bar.set_margin_top(6);
    bar.set_margin_bottom(6);
    let button = |icon: &str, tip: &str, action: &str| {
        gtk::Button::builder()
            .icon_name(icon)
            .tooltip_text(tip)
            .action_name(action)
            .css_classes(["flat"])
            .build()
    };
    bar.append(&button(
        "go-up-symbolic",
        "Parent folder (Backspace)",
        "local.up",
    ));
    bar.append(&button("go-home-symbolic", "Home folder", "local.home"));
    bar.append(&button(
        "view-refresh-symbolic",
        "Refresh (F5)",
        "local.refresh",
    ));
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    bar.append(&spacer);
    bar.append(&button(
        "folder-new-symbolic",
        "New folder…",
        "local.new-folder",
    ));
    let menu = gio::Menu::new();
    menu.append(Some("_Show hidden files"), Some("local.show-hidden"));
    menu.append(Some("_Copy path"), Some("local.copy-path"));
    bar.append(
        &gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("More")
            .menu_model(&menu)
            .css_classes(["flat"])
            .build(),
    );
    bar
}

/// Row widgets: icon, name, modified time, size. Right click opens a
/// context menu; rows drag out as a file list (uploads when dropped on the
/// remote side, and works with other apps too).
fn row_factory(panel: Weak<LocalPanel>) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(move |_, obj| {
        let Some(list_item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let icon = gtk::Image::new();
        let name = gtk::Label::builder()
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let column = |name: &str, chars: i32| {
            gtk::Label::builder()
                .name(name)
                .xalign(1.0)
                .width_chars(chars)
                .css_classes(["dim-label", "caption", "numeric"])
                .build()
        };
        name.set_widget_name("name");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        row.append(&icon);
        row.append(&name);
        row.append(&column("modified", 16));
        row.append(&column("size", 8));
        list_item.set_child(Some(&row));

        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_SECONDARY)
            .build();
        let weak_item = list_item.downgrade();
        let p = panel.clone();
        click.connect_pressed(move |gesture, _, x, y| {
            let (Some(item), Some(p)) = (weak_item.upgrade(), p.upgrade()) else {
                return;
            };
            let pos = item.position();
            if pos == gtk::INVALID_LIST_POSITION {
                return;
            }
            if !p.selection.is_selected(pos) {
                p.selection.select_item(pos, true);
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
            if let Some(row) = gesture.widget() {
                context_menu(&row, x, y, p.selection.selection().size() > 1);
            }
        });
        row.add_controller(click);

        let drag = gtk::DragSource::new();
        drag.set_actions(gdk::DragAction::COPY);
        let weak_item = list_item.downgrade();
        let p = panel.clone();
        drag.connect_prepare(move |_, _, _| {
            let (item, p) = (weak_item.upgrade()?, p.upgrade()?);
            let pos = item.position();
            if pos == gtk::INVALID_LIST_POSITION {
                return None;
            }
            let paths = if p.selection.is_selected(pos) {
                p.selected_paths()
            } else {
                vec![p.cwd().join(p.info(pos)?.name())]
            };
            let files: Vec<gio::File> = paths.iter().map(gio::File::for_path).collect();
            Some(gdk::ContentProvider::for_value(
                &gdk::FileList::from_array(&files).to_value(),
            ))
        });
        let r = row.downgrade();
        drag.connect_drag_begin(move |src, _| {
            if let Some(row) = r.upgrade() {
                src.set_icon(Some(&gtk::WidgetPaintable::new(Some(&row))), 0, 0);
            }
        });
        row.add_controller(drag);
    });
    factory.connect_bind(|_, obj| {
        let Some(list_item) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let (Some(row), Some(info)) = (
            list_item.child().and_downcast::<gtk::Box>(),
            list_item.item().and_downcast::<gio::FileInfo>(),
        ) else {
            return;
        };
        let is_dir = info.file_type() == gio::FileType::Directory;
        let modified = info
            .modification_date_time()
            .and_then(|d| d.to_local().ok())
            .and_then(|d| d.format("%Y-%m-%d %H:%M").ok())
            .map(|s| s.to_string())
            .unwrap_or_default();
        let mut child = row.first_child();
        while let Some(w) = child {
            child = w.next_sibling();
            if let Some(icon) = w.downcast_ref::<gtk::Image>() {
                match info.symbolic_icon() {
                    Some(gicon) => icon.set_from_gicon(&gicon),
                    None => icon.set_icon_name(Some(if is_dir {
                        "folder-symbolic"
                    } else {
                        "text-x-generic-symbolic"
                    })),
                }
                continue;
            }
            let Some(label) = w.downcast_ref::<gtk::Label>() else {
                continue;
            };
            let text = match w.widget_name().as_str() {
                "name" => info.display_name().to_string(),
                "size" if !is_dir => file_panel::human_size(info.size().max(0) as u64),
                "modified" => modified.clone(),
                _ => String::new(),
            };
            label.set_text(&text);
        }
        row.set_tooltip_text(Some(&info.display_name()));
    });
    factory
}

fn context_menu(parent: &gtk::Widget, x: f64, y: f64, many: bool) {
    let menu = gio::Menu::new();
    let main = gio::Menu::new();
    main.append(Some("_Upload to server"), Some("local.upload"));
    if !many {
        main.append(Some("_Open"), Some("local.open"));
    }
    menu.append_section(None, &main);
    let edit = gio::Menu::new();
    if !many {
        edit.append(Some("_Rename…"), Some("local.rename"));
    }
    edit.append(Some("_Copy path"), Some("local.copy-path"));
    edit.append(Some("Move to _Trash"), Some("local.trash"));
    menu.append_section(None, &edit);

    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    popover.set_parent(parent);
    popover.set_has_arrow(false);
    popover.set_halign(gtk::Align::Start);
    popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    popover.connect_closed(|p| {
        let p = p.clone();
        glib::idle_add_local_once(move || p.unparent());
    });
    popover.popup();
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// `~` and `~/x` typed in the path entry mean the home folder.
fn expand_tilde(text: &str) -> PathBuf {
    match text.strip_prefix('~') {
        Some("") => glib::home_dir(),
        Some(rest) if rest.starts_with('/') => glib::home_dir().join(&rest[1..]),
        _ => PathBuf::from(text),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilde() {
        let home = glib::home_dir();
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("~/a/b"), home.join("a/b"));
        assert_eq!(expand_tilde("/etc"), PathBuf::from("/etc"));
        assert_eq!(expand_tilde("~bob"), PathBuf::from("~bob"));
    }
}
