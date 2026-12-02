use adw::prelude::*;
use corrosion_core::SessionProfile;
use corrosion_store::ProfileStore;
use tracing::warn;

use crate::{editor, remote, sidebar, terminal};

/// Build the main window: saved-sessions sidebar on the left, tabbed
/// sessions on the right.
pub fn build(app: &adw::Application) -> adw::ApplicationWindow {
    let tab_view = adw::TabView::new();
    let tab_bar = adw::TabBar::builder()
        .view(&tab_view)
        .autohide(false)
        .build();

    let header = adw::HeaderBar::new();
    header.pack_start(&new_tab_menu(&tab_view));

    let content = adw::ToolbarView::new();
    content.add_top_bar(&header);
    content.add_top_bar(&tab_bar);
    content.set_content(Some(&tab_view));

    let store = ProfileStore::default_path()
        .and_then(ProfileStore::load)
        .unwrap_or_else(|e| {
            warn!("could not load saved sessions: {e}");
            ProfileStore::load(std::env::temp_dir().join("corrosionshell-sessions.toml"))
                .expect("empty store")
        });

    let tabs = tab_view.clone();
    let sidebar = sidebar::build(store.profiles(), move |profile: &SessionProfile| {
        remote::open_session(&tabs, profile.clone());
    });

    let split = adw::OverlaySplitView::builder()
        .sidebar(&sidebar)
        .content(&content)
        .min_sidebar_width(240.0)
        .max_sidebar_width(320.0)
        .sidebar_width_fraction(0.22)
        .build();

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("CorrosionShell")
        .default_width(1200)
        .default_height(760)
        .content(&split)
        .build();

    // Start with a local shell so the window is never empty.
    terminal::open_local(&tab_view);
    window
}

fn new_tab_menu(tab_view: &adw::TabView) -> gtk::MenuButton {
    let popover = gtk::Popover::new();
    let list = gtk::Box::new(gtk::Orientation::Vertical, 4);

    let local = gtk::Button::with_label("Local terminal");
    let tv = tab_view.clone();
    let pop = popover.clone();
    local.connect_clicked(move |_| {
        terminal::open_local(&tv);
        pop.popdown();
    });

    let scratch = gtk::Button::with_label("Scratch editor");
    let tv = tab_view.clone();
    let pop = popover.clone();
    scratch.connect_clicked(move |_| {
        editor::open(&tv, "untitled.txt", "", None);
        pop.popdown();
    });

    for b in [&local, &scratch] {
        b.add_css_class("flat");
        list.append(b);
    }
    popover.set_child(Some(&list));

    gtk::MenuButton::builder()
        .icon_name("tab-new-symbolic")
        .tooltip_text("New tab")
        .popover(&popover)
        .build()
}
