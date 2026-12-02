use std::rc::Rc;

use adw::prelude::*;
use corrosion_core::{Protocol, SessionProfile};

/// Saved-sessions list. Activating a row calls `on_open`.
pub fn build(
    profiles: &[SessionProfile],
    on_open: impl Fn(&SessionProfile) + 'static,
) -> gtk::Widget {
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::Single)
        .css_classes(["navigation-sidebar"])
        .build();

    let profiles: Rc<Vec<SessionProfile>> = Rc::new(profiles.to_vec());
    for p in profiles.iter() {
        let subtitle = format!("{}@{}:{}", p.username, p.host, p.port);
        let row = adw::ActionRow::builder()
            .title(&p.name)
            .subtitle(&subtitle)
            .activatable(true)
            .build();
        row.add_prefix(&gtk::Image::from_icon_name(icon_for(p.protocol)));
        list.append(&row);
    }

    let ps = profiles.clone();
    list.connect_row_activated(move |_, row| {
        if let Some(p) = usize::try_from(row.index()).ok().and_then(|i| ps.get(i)) {
            on_open(p);
        }
    });

    let body: gtk::Widget = if profiles.is_empty() {
        adw::StatusPage::builder()
            .icon_name("network-server-symbolic")
            .title("No saved sessions")
            .description("Saved sessions appear here.")
            .build()
            .upcast()
    } else {
        gtk::ScrolledWindow::builder()
            .child(&list)
            .vexpand(true)
            .build()
            .upcast()
    };

    let header = adw::HeaderBar::builder()
        .show_end_title_buttons(false)
        .title_widget(&adw::WindowTitle::new("Sessions", ""))
        .build();
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&body));
    view.set_width_request(240);
    view.upcast()
}

fn icon_for(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::Ssh => "utilities-terminal-symbolic",
        Protocol::Sftp | Protocol::Ftp | Protocol::Ftps => "folder-remote-symbolic",
        Protocol::Rdp => "video-display-symbolic",
    }
}
