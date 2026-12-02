use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use corrosion_core::{Protocol, SessionProfile};
use uuid::Uuid;

/// What the user did in the sidebar.
#[derive(Debug, Clone, Copy)]
pub enum SidebarAction {
    New,
    Open(Uuid),
    Edit(Uuid),
    Duplicate(Uuid),
    Delete(Uuid),
}

/// Saved-sessions list, grouped by folder.
#[derive(Clone)]
pub struct Sidebar {
    root: adw::ToolbarView,
    stack: gtk::Stack,
    list: gtk::ListBox,
    ids: Rc<RefCell<Vec<Uuid>>>,
    /// Folder of each row, for the group headers.
    groups: Rc<RefCell<Vec<String>>>,
    on_action: Rc<dyn Fn(SidebarAction)>,
}

impl Sidebar {
    pub fn new(on_action: impl Fn(SidebarAction) + 'static) -> Self {
        let on_action: Rc<dyn Fn(SidebarAction)> = Rc::new(on_action);
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::Single)
            .css_classes(["navigation-sidebar"])
            .build();
        let ids: Rc<RefCell<Vec<Uuid>>> = Rc::default();
        let groups: Rc<RefCell<Vec<String>>> = Rc::default();

        let (i, act) = (ids.clone(), on_action.clone());
        list.connect_row_activated(move |_, row| {
            let id = usize::try_from(row.index())
                .ok()
                .and_then(|n| i.borrow().get(n).copied());
            if let Some(id) = id {
                act(SidebarAction::Open(id));
            }
        });

        let g = groups.clone();
        list.set_header_func(move |row, before| {
            let groups = g.borrow();
            let group = |r: &gtk::ListBoxRow| {
                usize::try_from(r.index())
                    .ok()
                    .and_then(|n| groups.get(n).cloned())
                    .unwrap_or_default()
            };
            let mine = group(row);
            let prev = before.map(group);
            if !mine.is_empty() && prev.as_deref() != Some(mine.as_str()) {
                let label = gtk::Label::builder()
                    .label(&mine)
                    .xalign(0.0)
                    .margin_start(12)
                    .margin_top(12)
                    .margin_bottom(6)
                    .css_classes(["heading", "dim-label"])
                    .build();
                row.set_header(Some(&label));
            } else {
                row.set_header(gtk::Widget::NONE);
            }
        });

        let new_button = gtk::Button::builder()
            .label("_New Connection")
            .use_underline(true)
            .halign(gtk::Align::Center)
            .css_classes(["pill", "suggested-action"])
            .build();
        let act = on_action.clone();
        new_button.connect_clicked(move |_| act(SidebarAction::New));
        let empty = adw::StatusPage::builder()
            .icon_name("network-server-symbolic")
            .title("No Saved Sessions")
            .description("Add a server to connect to it with one click.")
            .child(&new_button)
            .build();
        empty.add_css_class("compact");

        let stack = gtk::Stack::new();
        stack.add_named(&empty, Some("empty"));
        stack.add_named(
            &gtk::ScrolledWindow::builder()
                .child(&list)
                .vexpand(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .build(),
            Some("list"),
        );

        let add = gtk::Button::builder()
            .icon_name("list-add-symbolic")
            .tooltip_text("New Connection (Ctrl+N)")
            .build();
        let act = on_action.clone();
        add.connect_clicked(move |_| act(SidebarAction::New));
        let header = adw::HeaderBar::builder()
            .show_end_title_buttons(false)
            .title_widget(&adw::WindowTitle::new("Sessions", ""))
            .build();
        header.pack_start(&add);

        let root = adw::ToolbarView::new();
        root.add_top_bar(&header);
        root.set_content(Some(&stack));
        root.set_width_request(240);

        Self {
            root,
            stack,
            list,
            ids,
            groups,
            on_action,
        }
    }

    pub fn widget(&self) -> &adw::ToolbarView {
        &self.root
    }

    /// Replace the list with `profiles`, sorted by folder then name.
    pub fn set_profiles(&self, profiles: &[SessionProfile]) {
        let mut sorted: Vec<&SessionProfile> = profiles.iter().collect();
        sorted.sort_by_key(|p| {
            (
                p.group.clone().unwrap_or_default().to_lowercase(),
                p.name.to_lowercase(),
            )
        });

        self.list.remove_all();
        *self.ids.borrow_mut() = sorted.iter().map(|p| p.id).collect();
        *self.groups.borrow_mut() = sorted
            .iter()
            .map(|p| p.group.clone().unwrap_or_default())
            .collect();
        for p in &sorted {
            self.list.append(&self.row(p));
        }
        self.list.invalidate_headers();
        self.stack
            .set_visible_child_name(if sorted.is_empty() { "empty" } else { "list" });
    }

    fn row(&self, p: &SessionProfile) -> adw::ActionRow {
        let target = if p.username.is_empty() {
            p.host.clone()
        } else {
            format!("{}@{}", p.username, p.host)
        };
        let subtitle = if p.port == p.protocol.default_port() {
            target
        } else {
            format!("{target}:{}", p.port)
        };
        let row = adw::ActionRow::builder()
            .title(glib_escape(&p.name))
            .subtitle(glib_escape(&subtitle))
            .activatable(true)
            .tooltip_text(format!("Connect ({})", protocol_name(p.protocol)))
            .build();
        row.add_prefix(&gtk::Image::from_icon_name(icon_for(p.protocol)));
        row.add_suffix(&self.row_menu(p.id));
        row
    }

    fn row_menu(&self, id: Uuid) -> gtk::MenuButton {
        let popover = gtk::Popover::new();
        let items = gtk::Box::new(gtk::Orientation::Vertical, 2);
        type MakeAction = fn(Uuid) -> SidebarAction;
        let entries: [(&str, MakeAction); 4] = [
            ("_Connect", SidebarAction::Open),
            ("_Edit…", SidebarAction::Edit),
            ("D_uplicate", SidebarAction::Duplicate),
            ("_Delete…", SidebarAction::Delete),
        ];
        for (label, make) in entries {
            let b = gtk::Button::builder()
                .label(label)
                .use_underline(true)
                .css_classes(["flat"])
                .build();
            if let Some(child) = b.child().and_downcast::<gtk::Label>() {
                child.set_xalign(0.0);
            }
            let (act, pop) = (self.on_action.clone(), popover.clone());
            b.connect_clicked(move |_| {
                pop.popdown();
                act(make(id));
            });
            items.append(&b);
        }
        popover.set_child(Some(&items));
        gtk::MenuButton::builder()
            .icon_name("view-more-symbolic")
            .tooltip_text("Session options")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .popover(&popover)
            .build()
    }
}

fn glib_escape(s: &str) -> String {
    gtk::glib::markup_escape_text(s).to_string()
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
