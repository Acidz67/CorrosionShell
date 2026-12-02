//! RDP tabs. The remote desktop itself arrives with the RDP backend.

use corrosion_core::SessionProfile;

pub fn open(tab_view: &adw::TabView, profile: SessionProfile, _initial_secret: Option<String>) {
    let page = adw::StatusPage::builder()
        .icon_name("preferences-desktop-remote-desktop-symbolic")
        .title(&profile.name)
        .description("Remote desktop sessions are not available in this build yet.")
        .build();
    let tab = tab_view.append(&page);
    tab.set_title(&profile.name);
    tab_view.set_selected_page(&tab);
}
