//! Saved-sessions sidebar, modelled on MobaXterm's session tree.
//!
//! * Folders nest ("Work/Prod") and can be collapsed; the state is saved.
//! * Double-click or Enter connects; a folder toggles open and closed.
//! * Right-click (or the Menu key) opens a context menu for the session,
//!   folder or empty space under the pointer.
//! * Sessions and folders can be dragged onto folders, or onto empty space
//!   to move them to the top level.
//! * The search box filters by name, host, user, folder and protocol. Text
//!   like `deploy@web01:2222` or `rdp://10.0.0.5` offers a quick connect
//!   without saving a session. Typing anywhere in the list starts a search.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use corrosion_core::session_tree::{
    self, TreeRow, build_tree, folder_name, is_in_folder, parse_quick_connect,
};
use corrosion_core::{Protocol, SessionProfile};
use gtk::{gdk, gio, glib};
use uuid::Uuid;

/// What the user did in the sidebar. The window owns the store and the
/// dialogs, so the sidebar only reports intents.
#[derive(Debug, Clone)]
pub enum SidebarAction {
    /// New session, optionally inside a folder.
    New {
        folder: Option<String>,
    },
    Open(Uuid),
    Edit(Uuid),
    Duplicate(Uuid),
    Delete(Uuid),
    /// Move a session to a folder (`None` = top level).
    MoveSession {
        id: Uuid,
        folder: Option<String>,
    },
    NewFolder {
        parent: Option<String>,
    },
    RenameFolder(String),
    /// Move a folder into another one (`None` = top level).
    MoveFolder {
        from: String,
        into: Option<String>,
    },
    DeleteFolder(String),
    /// Open every session in the folder and its subfolders.
    ConnectAll(String),
    SetCollapsed {
        folders: Vec<String>,
        collapsed: bool,
    },
    /// Connect to a host typed in the search box, without saving it.
    QuickConnect(SessionProfile),
}

/// Indent per tree level, in pixels.
const INDENT: i32 = 16;
/// Width of the folder expander, so session icons line up with folder icons.
const EXPANDER: i32 = 24;

/// Handler of a `sidebar.*` action, given its parameter.
type ActionFn = Box<dyn Fn(&Rc<Inner>, &glib::Variant)>;

/// Drag payload prefixes.
const DRAG_SESSION: &str = "session:";
const DRAG_FOLDER: &str = "folder:";

#[derive(Clone)]
pub struct Sidebar(Rc<Inner>);

struct Inner {
    root: adw::ToolbarView,
    search: gtk::SearchEntry,
    stack: gtk::Stack,
    list: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    profiles: RefCell<HashMap<Uuid, SessionProfile>>,
    folders: RefCell<Vec<String>>,
    collapsed: RefCell<HashSet<String>>,
    /// The tree rows currently shown, by list index.
    rows: RefCell<Vec<TreeRow>>,
    /// Quick-connect target for the search text, shown as the last row.
    quick: RefCell<Option<SessionProfile>>,
    on_action: Box<dyn Fn(SidebarAction)>,
}

/// What a list row stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    Session(Uuid),
    Folder(String),
    Quick,
}

impl Sidebar {
    pub fn new(on_action: impl Fn(SidebarAction) + 'static) -> Self {
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .activate_on_single_click(false)
            .css_classes(["navigation-sidebar"])
            .build();
        let scroller = gtk::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();

        let search = gtk::SearchEntry::builder()
            .placeholder_text("Search or user@host")
            .margin_start(6)
            .margin_end(6)
            .margin_bottom(6)
            .build();
        search.set_key_capture_widget(Some(&list));

        let new_button = gtk::Button::builder()
            .label("_New Session")
            .use_underline(true)
            .halign(gtk::Align::Center)
            .action_name("sidebar.new-session")
            .action_target(&"".to_variant())
            .css_classes(["pill", "suggested-action"])
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("network-server-symbolic")
            .title("No Saved Sessions")
            .description(
                "Add a server to connect to it with a double-click, or type user@host above.",
            )
            .child(&new_button)
            .build();
        empty.add_css_class("compact");
        let no_match = adw::StatusPage::builder()
            .icon_name("edit-find-symbolic")
            .title("No Matching Sessions")
            .description("Type user@host to connect without saving.")
            .build();
        no_match.add_css_class("compact");

        let stack = gtk::Stack::new();
        stack.add_named(&empty, Some("empty"));
        stack.add_named(&no_match, Some("no-match"));
        stack.add_named(&scroller, Some("list"));

        let add_menu = gio::Menu::new();
        add_menu.append(Some("New _Session…"), Some("sidebar.new-session::"));
        add_menu.append(Some("New _Folder…"), Some("sidebar.new-folder::"));
        let add = gtk::MenuButton::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("New session or folder")
            .menu_model(&add_menu)
            .build();
        let header = adw::HeaderBar::builder()
            .show_end_title_buttons(false)
            .title_widget(&adw::WindowTitle::new("Sessions", ""))
            .build();
        header.pack_start(&add);

        let root = adw::ToolbarView::new();
        root.add_top_bar(&header);
        root.add_top_bar(&search);
        root.set_content(Some(&stack));
        root.set_width_request(240);

        let inner = Rc::new(Inner {
            root,
            search,
            stack,
            list,
            scroller,
            profiles: RefCell::default(),
            folders: RefCell::default(),
            collapsed: RefCell::default(),
            rows: RefCell::default(),
            quick: RefCell::default(),
            on_action: Box::new(on_action),
        });
        Inner::connect(&inner);
        Sidebar(inner)
    }

    pub fn widget(&self) -> &adw::ToolbarView {
        &self.0.root
    }

    /// Focus the search box (Ctrl+Shift+K).
    pub fn focus_search(&self) {
        self.0.search.grab_focus();
        self.0.search.select_region(0, -1);
    }

    /// Replace the tree contents. `folders` may include empty folders.
    pub fn set_data(&self, profiles: &[SessionProfile], folders: &[String], collapsed: &[String]) {
        let inner = &self.0;
        *inner.profiles.borrow_mut() = profiles.iter().map(|p| (p.id, p.clone())).collect();
        *inner.folders.borrow_mut() = folders.to_vec();
        *inner.collapsed.borrow_mut() = collapsed.iter().cloned().collect();
        inner.render();
    }
}

impl Inner {
    fn emit(&self, action: SidebarAction) {
        (self.on_action)(action);
    }

    fn connect(this: &Rc<Self>) {
        let w = Rc::downgrade(this);
        this.list.connect_row_activated(move |_, row| {
            if let Some(this) = w.upgrade() {
                this.activate(row.index());
            }
        });

        // Search.
        let w = Rc::downgrade(this);
        this.search.connect_search_changed(move |_| {
            if let Some(this) = w.upgrade() {
                this.render();
            }
        });
        let w = Rc::downgrade(this);
        this.search.connect_activate(move |search| {
            let Some(this) = w.upgrade() else { return };
            // First session in the results, else the quick-connect row.
            let first = this.rows.borrow().iter().find_map(|r| match r {
                TreeRow::Session { id, .. } => Some(*id),
                TreeRow::Folder { .. } => None,
            });
            // Back to the full tree once something is opened.
            match first {
                Some(id) => {
                    search.set_text("");
                    this.emit(SidebarAction::Open(id));
                }
                None => {
                    let quick = this.quick.borrow().clone();
                    if let Some(p) = quick {
                        search.set_text("");
                        this.emit(SidebarAction::QuickConnect(p));
                    }
                }
            }
        });
        let w = Rc::downgrade(this);
        this.search.connect_stop_search(move |s| {
            s.set_text("");
            if let Some(this) = w.upgrade() {
                this.focus_selected();
            }
        });
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(this);
        keys.connect_key_pressed(move |_, key, _, _| {
            let Some(this) = w.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if key == gdk::Key::Down
                && let Some(row) = this.list.row_at_index(0)
            {
                this.list.select_row(Some(&row));
                row.grab_focus();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        this.search.add_controller(keys);

        // Keyboard on the tree.
        let keys = gtk::EventControllerKey::new();
        let w = Rc::downgrade(this);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(this) = w.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if this.on_key(key, state) {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        this.list.add_controller(keys);

        // Context menu: right-click, or long-press on touch screens.
        let click = gtk::GestureClick::builder()
            .button(gdk::BUTTON_SECONDARY)
            .build();
        let w = Rc::downgrade(this);
        click.connect_pressed(move |g, _, x, y| {
            if let Some(this) = w.upgrade() {
                g.set_state(gtk::EventSequenceState::Claimed);
                this.context_menu_at(x, y);
            }
        });
        this.list.add_controller(click);
        let press = gtk::GestureLongPress::new();
        press.set_touch_only(true);
        let w = Rc::downgrade(this);
        press.connect_pressed(move |_, x, y| {
            if let Some(this) = w.upgrade() {
                this.context_menu_at(x, y);
            }
        });
        this.list.add_controller(press);

        Self::connect_drop(this);
        this.root
            .insert_action_group("sidebar", Some(&Self::actions(this)));
    }

    /// The `sidebar.*` actions used by the menus.
    fn actions(this: &Rc<Self>) -> gio::SimpleActionGroup {
        let group = gio::SimpleActionGroup::new();
        let add = |name: &str, ty: Option<&glib::VariantTy>, f: ActionFn| {
            let action = gio::SimpleAction::new(name, ty);
            let w = Rc::downgrade(this);
            action.connect_activate(move |_, param| {
                if let (Some(this), Some(param)) = (w.upgrade(), param) {
                    f(&this, param);
                }
            });
            group.add_action(&action);
        };
        let s = Some(glib::VariantTy::STRING);

        fn id(v: &glib::Variant) -> Option<Uuid> {
            v.str().and_then(|s| Uuid::parse_str(s).ok())
        }
        fn folder(v: &glib::Variant) -> Option<String> {
            v.str().filter(|s| !s.is_empty()).map(str::to_owned)
        }
        type MakeSession = fn(Uuid) -> SidebarAction;
        let per_session: [(&str, MakeSession); 4] = [
            ("connect", SidebarAction::Open),
            ("edit", SidebarAction::Edit),
            ("duplicate", SidebarAction::Duplicate),
            ("delete", SidebarAction::Delete),
        ];
        for (name, make) in per_session {
            add(
                name,
                s,
                Box::new(move |this, v| {
                    if let Some(id) = id(v) {
                        this.emit(make(id));
                    }
                }),
            );
        }
        add(
            "copy-address",
            s,
            Box::new(|this, v| {
                let p = id(v).and_then(|id| this.profiles.borrow().get(&id).cloned());
                if let Some(p) = p {
                    this.list.clipboard().set_text(&address(&p));
                }
            }),
        );
        add(
            "move-session-to",
            s,
            Box::new(|this, v| {
                let Some(id) = id(v) else { return };
                let Some(p) = this.profiles.borrow().get(&id).cloned() else {
                    return;
                };
                let current = p.group.unwrap_or_default();
                let choices: Vec<String> = std::iter::once(String::new())
                    .chain(this.all_folders())
                    .filter(|f| *f != current)
                    .collect();
                let w = Rc::downgrade(this);
                this.choose_folder(
                    &format!("Move “{}” To", p.name),
                    choices,
                    move |folder| {
                        if let Some(this) = w.upgrade() {
                            this.emit(SidebarAction::MoveSession { id, folder });
                        }
                    },
                );
            }),
        );
        add(
            "move-folder-to",
            s,
            Box::new(|this, v| {
                let Some(from) = folder(v) else { return };
                let parent = session_tree::parent_folder(&from).unwrap_or("").to_owned();
                let choices: Vec<String> = std::iter::once(String::new())
                    .chain(this.all_folders())
                    .filter(|f| *f != parent && !is_in_folder(f, &from))
                    .collect();
                let w = Rc::downgrade(this);
                let title = format!("Move “{}” To", folder_name(&from));
                this.choose_folder(&title, choices, move |into| {
                    if let Some(this) = w.upgrade() {
                        this.emit(SidebarAction::MoveFolder {
                            from: from.clone(),
                            into,
                        });
                    }
                });
            }),
        );
        add(
            "new-session",
            s,
            Box::new(|this, v| {
                this.emit(SidebarAction::New { folder: folder(v) });
            }),
        );
        add(
            "new-folder",
            s,
            Box::new(|this, v| {
                this.emit(SidebarAction::NewFolder { parent: folder(v) });
            }),
        );
        type MakeFolder = fn(String) -> SidebarAction;
        let per_folder: [(&str, MakeFolder); 3] = [
            ("rename-folder", SidebarAction::RenameFolder),
            ("delete-folder", SidebarAction::DeleteFolder),
            ("connect-all", SidebarAction::ConnectAll),
        ];
        for (name, make) in per_folder {
            add(
                name,
                s,
                Box::new(move |this, v| {
                    if let Some(f) = folder(v) {
                        this.emit(make(f));
                    }
                }),
            );
        }
        for (name, collapsed) in [("expand-all", false), ("collapse-all", true)] {
            add(
                name,
                s,
                Box::new(move |this, v| {
                    // Empty = every folder; otherwise the folder and its subfolders.
                    let root = folder(v);
                    let folders: Vec<String> = this
                        .all_folders()
                        .into_iter()
                        .filter(|f| root.as_deref().is_none_or(|r| is_in_folder(f, r)))
                        .collect();
                    this.emit(SidebarAction::SetCollapsed { folders, collapsed });
                }),
            );
        }
        group
    }

    /// Ask which folder to move something to. `choices` are folder paths,
    /// with "" for the top level. `on_pick` gets `None` for the top level.
    fn choose_folder(
        &self,
        heading: &str,
        choices: Vec<String>,
        on_pick: impl Fn(Option<String>) + 'static,
    ) {
        if choices.is_empty() {
            return;
        }
        let labels: Vec<String> = choices
            .iter()
            .map(|f| {
                if f.is_empty() {
                    "Top Level".to_owned()
                } else {
                    f.replace('/', " › ")
                }
            })
            .collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let dropdown = gtk::DropDown::from_strings(&labels);
        dropdown.set_enable_search(choices.len() > 8);
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .extra_child(&dropdown)
            .build();
        dialog.add_responses(&[("cancel", "_Cancel"), ("move", "_Move")]);
        dialog.set_response_appearance("move", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("move"));
        dialog.set_close_response("cancel");
        let d = dropdown.clone();
        dialog.choose(Some(&self.root), gio::Cancellable::NONE, move |response| {
            if response != "move" {
                return;
            }
            let picked = usize::try_from(d.selected())
                .ok()
                .and_then(|i| choices.get(i))
                .cloned();
            if let Some(folder) = picked {
                on_pick((!folder.is_empty()).then_some(folder));
            }
        });
    }

    /// Every folder including implied parents, sorted.
    fn all_folders(&self) -> Vec<String> {
        let mut all: Vec<String> = self
            .folders
            .borrow()
            .iter()
            .flat_map(|f| {
                session_tree::folder_and_ancestors(f)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .chain(
                self.profiles
                    .borrow()
                    .values()
                    .filter_map(|p| p.group.clone()),
            )
            .collect();
        all.sort_by_key(|f| f.to_lowercase());
        all.dedup();
        all
    }

    fn key_at(&self, index: i32) -> Option<Key> {
        let index = usize::try_from(index).ok()?;
        let rows = self.rows.borrow();
        match rows.get(index) {
            Some(TreeRow::Session { id, .. }) => Some(Key::Session(*id)),
            Some(TreeRow::Folder { path, .. }) => Some(Key::Folder(path.clone())),
            None if index == rows.len() && self.quick.borrow().is_some() => Some(Key::Quick),
            None => None,
        }
    }

    fn selected_key(&self) -> Option<Key> {
        self.key_at(self.list.selected_row()?.index())
    }

    fn activate(&self, index: i32) {
        match self.key_at(index) {
            Some(Key::Session(id)) => self.emit(SidebarAction::Open(id)),
            Some(Key::Folder(path)) => self.toggle(&path),
            Some(Key::Quick) => {
                let quick = self.quick.borrow().clone();
                if let Some(p) = quick {
                    self.emit(SidebarAction::QuickConnect(p));
                }
            }
            None => {}
        }
    }

    fn is_expanded(&self, path: &str) -> bool {
        !self.collapsed.borrow().contains(path)
    }

    fn toggle(&self, path: &str) {
        if self.filtering() {
            return; // Everything is expanded while searching.
        }
        self.emit(SidebarAction::SetCollapsed {
            folders: vec![path.to_owned()],
            collapsed: self.is_expanded(path),
        });
    }

    fn filtering(&self) -> bool {
        !self.search.text().trim().is_empty()
    }

    fn on_key(&self, key: gdk::Key, state: gdk::ModifierType) -> bool {
        let Some(row) = self.list.selected_row() else {
            return false;
        };
        let selected = self.key_at(row.index());
        let shift = state.contains(gdk::ModifierType::SHIFT_MASK);
        match (key, selected) {
            (gdk::Key::Menu, _) | (gdk::Key::F10, _) if key == gdk::Key::Menu || shift => {
                if let Some(b) = row.compute_bounds(&self.list) {
                    self.context_menu_at(
                        f64::from(b.x()) + 24.0,
                        f64::from(b.y() + b.height() / 2.0),
                    );
                }
                true
            }
            (gdk::Key::Left, Some(Key::Folder(path)))
                if self.is_expanded(&path) && !self.filtering() =>
            {
                self.toggle(&path);
                true
            }
            (gdk::Key::Right, Some(Key::Folder(path))) if !self.is_expanded(&path) => {
                self.toggle(&path);
                true
            }
            // Left on a closed folder or a session jumps to the parent folder.
            (gdk::Key::Left, Some(k @ (Key::Folder(_) | Key::Session(_)))) => {
                let parent = match k {
                    Key::Folder(path) => session_tree::parent_folder(&path).map(str::to_owned),
                    Key::Session(id) => self
                        .profiles
                        .borrow()
                        .get(&id)
                        .and_then(|p| p.group.clone()),
                    Key::Quick => None,
                };
                if let Some(parent) = parent {
                    self.select(&Key::Folder(parent), true);
                }
                true
            }
            (gdk::Key::Delete | gdk::Key::KP_Delete, Some(Key::Session(id))) => {
                self.emit(SidebarAction::Delete(id));
                true
            }
            (gdk::Key::Delete | gdk::Key::KP_Delete, Some(Key::Folder(path))) => {
                self.emit(SidebarAction::DeleteFolder(path));
                true
            }
            (gdk::Key::F2, Some(Key::Session(id))) => {
                self.emit(SidebarAction::Edit(id));
                true
            }
            (gdk::Key::F2, Some(Key::Folder(path))) => {
                self.emit(SidebarAction::RenameFolder(path));
                true
            }
            _ => false,
        }
    }

    // ---- Rendering ----------------------------------------------------

    fn render(&self) {
        let selected = self.selected_key();
        let had_focus = self.list.focus_child().is_some();
        let scroll = self.scroller.vadjustment().value();

        let filter = self.search.text().to_string();
        let rows = {
            let profiles: Vec<SessionProfile> = self.profiles.borrow().values().cloned().collect();
            build_tree(
                &profiles,
                &self.folders.borrow(),
                &self.collapsed.borrow(),
                &filter,
            )
        };
        let quick = if filter.trim().is_empty() {
            None
        } else {
            parse_quick_connect(&filter)
        };

        self.list.remove_all();
        for row in &rows {
            let widget = match row {
                TreeRow::Folder {
                    path,
                    depth,
                    expanded,
                    sessions,
                } => self.folder_row(path, *depth, *expanded, *sessions),
                TreeRow::Session { id, depth } => match self.profiles.borrow().get(id) {
                    Some(p) => self.session_row(p, *depth),
                    None => continue,
                },
            };
            self.list.append(&widget);
        }
        if let Some(p) = &quick {
            self.list.append(&quick_row(p));
        }
        let empty = rows.is_empty() && quick.is_none();
        *self.rows.borrow_mut() = rows;
        *self.quick.borrow_mut() = quick;

        let page = if !empty {
            "list"
        } else if self.filtering() {
            "no-match"
        } else {
            "empty"
        };
        self.stack.set_visible_child_name(page);

        if let Some(key) = selected {
            self.select(&key, had_focus);
        }
        // Keep the scroll position once the new rows are measured.
        let adj = self.scroller.vadjustment();
        glib::idle_add_local_once(move || adj.set_value(scroll));
    }

    fn index_of(&self, key: &Key) -> Option<usize> {
        let rows = self.rows.borrow();
        match key {
            Key::Quick => self.quick.borrow().is_some().then_some(rows.len()),
            Key::Session(id) => rows
                .iter()
                .position(|r| matches!(r, TreeRow::Session { id: i, .. } if i == id)),
            Key::Folder(path) => rows
                .iter()
                .position(|r| matches!(r, TreeRow::Folder { path: p, .. } if p == path)),
        }
    }

    fn select(&self, key: &Key, focus: bool) {
        let row = self
            .index_of(key)
            .and_then(|i| self.list.row_at_index(i32::try_from(i).ok()?));
        if let Some(row) = row {
            self.list.select_row(Some(&row));
            if focus {
                row.grab_focus();
            }
        }
    }

    fn focus_selected(&self) {
        match self
            .list
            .selected_row()
            .or_else(|| self.list.row_at_index(0))
        {
            Some(row) => {
                self.list.select_row(Some(&row));
                row.grab_focus();
            }
            None => {
                self.list.grab_focus();
            }
        }
    }

    fn folder_row(
        &self,
        path: &str,
        depth: usize,
        expanded: bool,
        sessions: usize,
    ) -> gtk::ListBoxRow {
        // An arrow, not a button: buttons make rows much taller.
        let expander = gtk::Image::builder()
            .icon_name(if expanded {
                "pan-down-symbolic"
            } else {
                "pan-end-symbolic"
            })
            .tooltip_text(if expanded { "Collapse" } else { "Expand" })
            .width_request(EXPANDER)
            .opacity(if self.filtering() { 0.4 } else { 1.0 })
            .build();
        let click = gtk::GestureClick::new();
        let list = self.list.clone();
        click.connect_pressed(move |g, _, _, _| {
            g.set_state(gtk::EventSequenceState::Claimed);
            // Same path as a double-click on the row.
            if let Some(row) = g
                .widget()
                .and_then(|w| w.ancestor(gtk::ListBoxRow::static_type()))
                .and_downcast::<gtk::ListBoxRow>()
            {
                list.select_row(Some(&row));
                row.emit_activate();
            }
        });
        expander.add_controller(click);

        let icon = gtk::Image::from_icon_name(if expanded {
            "folder-open-symbolic"
        } else {
            "folder-symbolic"
        });
        let name = gtk::Label::builder()
            .label(folder_name(path))
            .xalign(0.0)
            .hexpand(true)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let count = gtk::Label::builder()
            .label(sessions.to_string())
            .css_classes(["dim-label", "caption", "numeric"])
            .build();

        let content = gtk::Box::builder()
            .spacing(6)
            .margin_start(indent(depth))
            .build();
        content.append(&expander);
        content.append(&icon);
        content.append(&name);
        content.append(&count);

        let row = gtk::ListBoxRow::builder()
            .child(&content)
            .tooltip_text(format!(
                "{path}\n{sessions} session{}",
                if sessions == 1 { "" } else { "s" }
            ))
            .build();
        row.update_property(&[gtk::accessible::Property::Label(&format!(
            "Folder {}, {sessions} sessions, {}",
            folder_name(path),
            if expanded { "expanded" } else { "collapsed" }
        ))]);
        add_drag_source(&row, format!("{DRAG_FOLDER}{path}"));
        row
    }

    fn session_row(&self, p: &SessionProfile, depth: usize) -> gtk::ListBoxRow {
        let icon = gtk::Image::from_icon_name(icon_for(p.protocol));
        icon.set_tooltip_text(Some(protocol_name(p.protocol)));
        let name = gtk::Label::builder()
            .label(&p.name)
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        let subtitle = gtk::Label::builder()
            .label(format!("{} · {}", protocol_name(p.protocol), address(p)))
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .css_classes(["dim-label", "caption"])
            .build();
        let text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .hexpand(true)
            .build();
        text.append(&name);
        text.append(&subtitle);

        let content = gtk::Box::builder()
            .spacing(8)
            .margin_start(indent(depth) + EXPANDER + 6)
            .margin_top(3)
            .margin_bottom(3)
            .build();
        content.append(&icon);
        content.append(&text);

        let row = gtk::ListBoxRow::builder()
            .child(&content)
            .tooltip_text(format!(
                "{} ({})\nDouble-click to connect",
                address(p),
                protocol_name(p.protocol)
            ))
            .build();
        add_drag_source(&row, format!("{DRAG_SESSION}{}", p.id));
        row
    }

    // ---- Context menu -----------------------------------------------------

    fn context_menu_at(&self, x: f64, y: f64) {
        let row = self.list.row_at_y(y as i32);
        if let Some(row) = &row {
            self.list.select_row(Some(row));
        }
        let key = row.and_then(|r| self.key_at(r.index()));
        let model = match key {
            Some(Key::Session(id)) => self.session_menu(id),
            Some(Key::Folder(path)) => self.folder_menu(&path),
            Some(Key::Quick) => return,
            None => {
                self.list.unselect_all();
                background_menu()
            }
        };
        // A fresh menu each time, sized for its own items. It hangs off the
        // root, because GtkListBox treats every child as a row.
        let menu = gtk::PopoverMenu::from_model(Some(&model));
        menu.set_has_arrow(false);
        menu.set_position(gtk::PositionType::Bottom);
        menu.set_halign(gtk::Align::Start);
        menu.set_parent(&self.root);
        menu.connect_closed(|m| {
            // Unparent after the clicked item's action has run.
            let m = m.clone();
            glib::idle_add_local_once(move || m.unparent());
        });
        // (x, y) is in list coordinates; the menu hangs off the root.
        let at = self
            .list
            .compute_point(&self.root, &gtk::graphene::Point::new(x as f32, y as f32))
            .unwrap_or_else(|| gtk::graphene::Point::new(x as f32, y as f32));
        menu.set_pointing_to(Some(&gdk::Rectangle::new(
            at.x() as i32,
            at.y() as i32,
            1,
            1,
        )));
        // Pop up once the click that opened it is over: popping up inside
        // the press handler gives the menu a stale, too-short size.
        glib::idle_add_local_once(move || menu.popup());
    }

    fn session_menu(&self, id: Uuid) -> gio::Menu {
        let target = id.to_string();
        let item = |label: &str, action: &str| {
            let item = gio::MenuItem::new(Some(label), None);
            item.set_action_and_target_value(Some(action), Some(&target.to_variant()));
            item
        };
        let menu = gio::Menu::new();
        let open = gio::Menu::new();
        open.append_item(&item("_Connect", "sidebar.connect"));
        menu.append_section(None, &open);

        let manage = gio::Menu::new();
        manage.append_item(&item("_Edit…", "sidebar.edit"));
        manage.append_item(&item("D_uplicate", "sidebar.duplicate"));
        manage.append_item(&item("Copy _Address", "sidebar.copy-address"));
        // A dialog, not a submenu: GTK sizes a popover with a submenu to the
        // submenu's height, which cuts off the main menu.
        manage.append_item(&item("_Move To…", "sidebar.move-session-to"));
        menu.append_section(None, &manage);

        let danger = gio::Menu::new();
        danger.append_item(&item("_Delete…", "sidebar.delete"));
        menu.append_section(None, &danger);
        menu
    }

    fn folder_menu(&self, path: &str) -> gio::Menu {
        let item = |label: &str, action: &str| {
            let item = gio::MenuItem::new(Some(label), None);
            item.set_action_and_target_value(Some(action), Some(&path.to_variant()));
            item
        };
        let count = {
            let profiles: Vec<SessionProfile> = self.profiles.borrow().values().cloned().collect();
            session_tree::sessions_in_folder(&profiles, path).len()
        };
        let menu = gio::Menu::new();
        if count > 0 {
            let open = gio::Menu::new();
            open.append_item(&item(
                &format!("_Connect All ({count})"),
                "sidebar.connect-all",
            ));
            menu.append_section(None, &open);
        }
        let create = gio::Menu::new();
        create.append_item(&item("New _Session Here…", "sidebar.new-session"));
        create.append_item(&item("New Sub_folder…", "sidebar.new-folder"));
        menu.append_section(None, &create);

        let manage = gio::Menu::new();
        manage.append_item(&item("_Rename…", "sidebar.rename-folder"));
        manage.append_item(&item("_Move To…", "sidebar.move-folder-to"));
        manage.append_item(&item("E_xpand All", "sidebar.expand-all"));
        manage.append_item(&item("C_ollapse All", "sidebar.collapse-all"));
        menu.append_section(None, &manage);

        let danger = gio::Menu::new();
        danger.append_item(&item("_Delete Folder…", "sidebar.delete-folder"));
        menu.append_section(None, &danger);
        menu
    }

    // ---- Drag and drop -----------------------------------------------------

    fn connect_drop(this: &Rc<Self>) {
        let target = gtk::DropTarget::new(glib::Type::STRING, gdk::DragAction::MOVE);
        target.set_preload(true);

        let w = Rc::downgrade(this);
        target.connect_motion(move |t, _, y| {
            let Some(this) = w.upgrade() else {
                return gdk::DragAction::empty();
            };
            let payload = t.value().and_then(|v| v.get::<String>().ok());
            let (dest, row) = this.drop_destination(y);
            match &row {
                Some(row) => this.list.drag_highlight_row(row),
                None => this.list.drag_unhighlight_row(),
            }
            if payload.is_some_and(|p| this.drop_allowed(&p, dest.as_deref())) {
                gdk::DragAction::MOVE
            } else {
                gdk::DragAction::empty()
            }
        });
        let list = this.list.clone();
        target.connect_leave(move |_| list.drag_unhighlight_row());

        let w: Weak<Inner> = Rc::downgrade(this);
        target.connect_drop(move |_, value, _, y| {
            let Some(this) = w.upgrade() else {
                return false;
            };
            this.list.drag_unhighlight_row();
            let Ok(payload) = value.get::<String>() else {
                return false;
            };
            let (dest, _) = this.drop_destination(y);
            if !this.drop_allowed(&payload, dest.as_deref()) {
                return false;
            }
            if let Some(id) = payload
                .strip_prefix(DRAG_SESSION)
                .and_then(|s| Uuid::parse_str(s).ok())
            {
                this.emit(SidebarAction::MoveSession { id, folder: dest });
            } else if let Some(from) = payload.strip_prefix(DRAG_FOLDER) {
                this.emit(SidebarAction::MoveFolder {
                    from: from.to_owned(),
                    into: dest,
                });
            }
            true
        });
        this.list.add_controller(target);
    }

    /// Folder a drop at `y` lands in (`None` = top level), and the folder
    /// row to highlight.
    fn drop_destination(&self, y: f64) -> (Option<String>, Option<gtk::ListBoxRow>) {
        let row = self.list.row_at_y(y as i32);
        let folder = match row.as_ref().and_then(|r| self.key_at(r.index())) {
            Some(Key::Folder(path)) => Some(path),
            Some(Key::Session(id)) => self
                .profiles
                .borrow()
                .get(&id)
                .and_then(|p| p.group.clone()),
            _ => None,
        };
        let highlight = folder.as_ref().and_then(|f| {
            let i = self.index_of(&Key::Folder(f.clone()))?;
            self.list.row_at_index(i32::try_from(i).ok()?)
        });
        (folder, highlight)
    }

    fn drop_allowed(&self, payload: &str, dest: Option<&str>) -> bool {
        if let Some(id) = payload
            .strip_prefix(DRAG_SESSION)
            .and_then(|s| Uuid::parse_str(s).ok())
        {
            let current = self
                .profiles
                .borrow()
                .get(&id)
                .and_then(|p| p.group.clone());
            return current.as_deref() != dest;
        }
        if let Some(from) = payload.strip_prefix(DRAG_FOLDER) {
            let parent = session_tree::parent_folder(from);
            return parent != dest && !dest.is_some_and(|d| is_in_folder(d, from));
        }
        false
    }
}

fn add_drag_source(row: &gtk::ListBoxRow, payload: String) {
    let source = gtk::DragSource::new();
    source.set_actions(gdk::DragAction::MOVE);
    source
        .connect_prepare(move |_, _, _| Some(gdk::ContentProvider::for_value(&payload.to_value())));
    let r = row.downgrade();
    source.connect_drag_begin(move |source, _| {
        if let Some(row) = r.upgrade() {
            source.set_icon(Some(&gtk::WidgetPaintable::new(Some(&row))), 0, 0);
        }
    });
    row.add_controller(source);
}

fn quick_row(p: &SessionProfile) -> gtk::ListBoxRow {
    let icon = gtk::Image::from_icon_name("network-transmit-receive-symbolic");
    let title = gtk::Label::builder()
        .label(address(p))
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    let subtitle = gtk::Label::builder()
        .label(format!(
            "Quick connect ({}), not saved",
            protocol_name(p.protocol)
        ))
        .xalign(0.0)
        .css_classes(["dim-label", "caption"])
        .build();
    let text = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .hexpand(true)
        .build();
    text.append(&title);
    text.append(&subtitle);
    let content = gtk::Box::builder()
        .spacing(8)
        .margin_start(indent(0) + EXPANDER + 6)
        .margin_top(3)
        .margin_bottom(3)
        .build();
    content.append(&icon);
    content.append(&text);
    gtk::ListBoxRow::builder()
        .child(&content)
        .tooltip_text("Quick connect without saving a session")
        .build()
}

fn background_menu() -> gio::Menu {
    let menu = gio::Menu::new();
    let create = gio::Menu::new();
    create.append(Some("New _Session…"), Some("sidebar.new-session::"));
    create.append(Some("New _Folder…"), Some("sidebar.new-folder::"));
    menu.append_section(None, &create);
    let view = gio::Menu::new();
    view.append(Some("E_xpand All"), Some("sidebar.expand-all::"));
    view.append(Some("C_ollapse All"), Some("sidebar.collapse-all::"));
    menu.append_section(None, &view);
    menu
}

fn indent(depth: usize) -> i32 {
    i32::try_from(depth).unwrap_or(0) * INDENT
}

/// `user@host[:port]`, with the port only when it is not the default.
pub fn address(p: &SessionProfile) -> String {
    let host = if p.host.contains(':') {
        format!("[{}]", p.host)
    } else {
        p.host.clone()
    };
    let target = if p.username.is_empty() {
        host
    } else {
        format!("{}@{host}", p.username)
    };
    if p.port == p.protocol.default_port() {
        target
    } else {
        format!("{target}:{}", p.port)
    }
}

pub fn protocol_name(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Ssh => "SSH",
        Protocol::Sftp => "SFTP",
        Protocol::Ftp => "FTP",
        Protocol::Ftps => "FTPS",
        Protocol::Rdp => "RDP",
    }
}

fn icon_for(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Ssh => "utilities-terminal-symbolic",
        Protocol::Sftp | Protocol::Ftp | Protocol::Ftps => "folder-remote-symbolic",
        Protocol::Rdp => "video-display-symbolic",
    }
}
