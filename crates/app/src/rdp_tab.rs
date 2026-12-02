//! RDP tabs (placeholder until the RDP backend lands).
use corrosion_core::SessionProfile;

pub fn open(tab_view: &adw::TabView, profile: SessionProfile, _initial_secret: Option<String>) {
    let page = adw::StatusPage::builder().title(&profile.name).build();
    let tab = tab_view.append(&page);
    tab.set_title(&profile.name);
    tab_view.set_selected_page(&tab);
}
