use std::cell::RefCell;
use std::rc::Rc;

use adw::gtk::prelude::*;
use adw::prelude::*;
use adw::{gio, gtk};

use crate::ui::style;

#[derive(Clone)]
pub struct PreferenceEntry {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub visible: bool,
}

pub type PreferencesChanged = Rc<dyn Fn(Vec<String>, Vec<String>)>;

pub struct GeneralPreferencesCallbacks {
    pub cache_changed: Rc<dyn Fn(u32)>,
    pub theme_changed: Rc<dyn Fn(String)>,
    pub episode_images_changed: Rc<dyn Fn(bool)>,
    pub playlist_scope_changed: Rc<dyn Fn(bool)>,
}

#[allow(clippy::too_many_arguments)]
pub fn general_page(
    size_mb: u32,
    theme: &str,
    use_episode_images: bool,
    play_whole_series: bool,
    cache_changed: Rc<dyn Fn(u32)>,
    theme_changed: Rc<dyn Fn(String)>,
    episode_images_changed: Rc<dyn Fn(bool)>,
    playlist_scope_changed: Rc<dyn Fn(bool)>,
) -> adw::PreferencesPage {
    general_page_with(
        size_mb,
        theme,
        use_episode_images,
        play_whole_series,
        GeneralPreferencesCallbacks {
            cache_changed,
            theme_changed,
            episode_images_changed,
            playlist_scope_changed,
        },
    )
}

pub fn general_page_with(
    size_mb: u32,
    theme: &str,
    use_episode_images: bool,
    play_whole_series: bool,
    callbacks: GeneralPreferencesCallbacks,
) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("General")
        .icon_name("preferences-system-symbolic")
        .build();
    let cache_group = adw::PreferencesGroup::builder()
        .title("Cache")
        .description("Oldest cached images and page data are removed when this limit is exceeded.")
        .build();
    let row = adw::ActionRow::builder()
        .title("Maximum cache size")
        .build();
    let adjustment = gtk::Adjustment::new(size_mb as f64, 16.0, 4096.0, 16.0, 64.0, 0.0);
    let spinner = gtk::SpinButton::new(Some(&adjustment), 1.0, 0);
    spinner.set_valign(gtk::Align::Center);
    let suffix = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    suffix.append(&spinner);
    suffix.append(&gtk::Label::new(Some("MB")));
    row.add_suffix(&suffix);
    cache_group.add(&row);
    page.add(&cache_group);
    let cache_changed = callbacks.cache_changed;
    spinner.connect_value_changed(move |spinner| cache_changed(spinner.value() as u32));

    let appearance_group = adw::PreferencesGroup::builder().title("Appearance").build();
    let themes = gtk::StringList::new(&["System Default", "Light", "Dark"]);
    let theme_row = adw::ComboRow::builder()
        .title("Theme")
        .model(&themes)
        .build();
    theme_row.set_selected(match theme {
        "light" => 1,
        "dark" => 2,
        _ => 0,
    });
    appearance_group.add(&theme_row);
    page.add(&appearance_group);
    let theme_changed = callbacks.theme_changed;
    theme_row.connect_selected_notify(move |row| {
        theme_changed(
            match row.selected() {
                1 => "light",
                2 => "dark",
                _ => "system",
            }
            .to_string(),
        );
    });

    let image_group = adw::PreferencesGroup::new();
    let image_row = adw::SwitchRow::builder()
        .title("Use episode images in Next Up and Continue Watching sections")
        .subtitle("Use episode images as thumbnails instead of the show's primary artwork.")
        .active(use_episode_images)
        .build();
    image_group.add(&image_row);
    page.add(&image_group);
    let episode_images_changed = callbacks.episode_images_changed;
    image_row.connect_active_notify(move |row| episode_images_changed(row.is_active()));

    let playback_group = adw::PreferencesGroup::new();
    let playlist_row = adw::SwitchRow::builder()
        .title("Play the whole series in the playlist")
        .subtitle("When disabled, only the current season is added to mpv.")
        .active(play_whole_series)
        .build();
    playback_group.add(&playlist_row);
    page.add(&playback_group);
    let playlist_scope_changed = callbacks.playlist_scope_changed;
    playlist_row.connect_active_notify(move |row| playlist_scope_changed(row.is_active()));
    page
}

pub fn reorder_page(
    title: &str,
    description: &str,
    icon: &str,
    entries: Vec<PreferenceEntry>,
    changed: PreferencesChanged,
    switch_tooltip: &str,
) -> adw::PreferencesPage {
    style::ensure_registered();
    let page = adw::PreferencesPage::builder()
        .title(title)
        .icon_name(icon)
        .build();
    let group = adw::PreferencesGroup::builder()
        .title(title)
        .description(description)
        .build();
    let list = gtk::ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.add_css_class("boxed-list");
    let end_drop_zone = gtk::Box::new(gtk::Orientation::Vertical, 0);
    end_drop_zone.set_size_request(-1, 28);
    end_drop_zone.set_hexpand(true);
    let rows = gtk::Box::new(gtk::Orientation::Vertical, 0);
    rows.append(&list);
    rows.append(&end_drop_zone);
    group.add(&rows);
    page.add(&group);

    let state = Rc::new(RefCell::new(entries));
    render_rows(&list, &state, &changed, switch_tooltip);
    add_end_drop_target(&end_drop_zone, &list, &state, &changed, switch_tooltip);
    page
}

fn render_rows(
    list: &gtk::ListBox,
    state: &Rc<RefCell<Vec<PreferenceEntry>>>,
    changed: &PreferencesChanged,
    switch_tooltip: &str,
) {
    for child in crate::ui::children(list) {
        list.remove(&child);
    }

    let total = state.borrow().len();
    for (entry_index, entry) in state.borrow().iter().cloned().enumerate() {
        let row = gtk::ListBoxRow::new();
        row.set_selectable(false);
        row.set_activatable(false);

        let handle = gtk::Button::from_icon_name("list-drag-handle-symbolic");
        handle.set_has_frame(false);
        handle.set_tooltip_text(Some("Drag to reorder"));
        handle.set_cursor_from_name(Some("grab"));

        let icon = gtk::Image::from_icon_name(&entry.icon);
        let title = gtk::Label::new(Some(&entry.name));
        title.set_xalign(0.0);
        title.set_hexpand(true);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);

        let switch = gtk::Switch::new();
        switch.set_active(entry.visible);
        switch.set_valign(gtk::Align::Center);
        switch.set_tooltip_text(Some(switch_tooltip));

        let divider = gtk::Separator::new(gtk::Orientation::Vertical);
        divider.set_margin_top(4);
        divider.set_margin_bottom(4);

        let menu = gtk::MenuButton::new();
        menu.set_icon_name("view-more-symbolic");
        menu.set_has_frame(false);
        menu.set_tooltip_text(Some("More options"));

        let menu_model = gio::Menu::new();
        menu_model.append(Some("Move Up"), Some("row.move-up"));
        menu_model.append(Some("Move Down"), Some("row.move-down"));
        let popover = gtk::PopoverMenu::from_model(Some(&menu_model));
        menu.set_popover(Some(&popover));

        let content = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        content.set_margin_top(8);
        content.set_margin_bottom(8);
        content.set_margin_start(12);
        content.set_margin_end(12);
        content.append(&handle);
        content.append(&icon);
        content.append(&title);
        content.append(&switch);
        content.append(&divider);
        content.append(&menu);
        row.set_child(Some(&content));

        {
            let state = state.clone();
            let changed = changed.clone();
            let id = entry.id.clone();
            switch.connect_active_notify(move |switch| {
                if let Some(item) = state.borrow_mut().iter_mut().find(|item| item.id == id) {
                    item.visible = switch.is_active();
                }
                notify_changed(&state, &changed);
            });
        }

        let source = gtk::DragSource::new();
        source.set_actions(gtk::gdk::DragAction::MOVE);
        let row_for_drag = row.downgrade();
        source.connect_drag_begin(move |source, _| {
            let Some(row) = row_for_drag.upgrade() else {
                return;
            };
            row.add_css_class("preference-drag-preview");
            let paintable = gtk::WidgetPaintable::new(Some(&row));
            source.set_icon(Some(&paintable), 16, 16);
        });
        let row_for_drag_end = row.downgrade();
        source.connect_drag_end(move |_, _, _| {
            if let Some(row) = row_for_drag_end.upgrade() {
                row.remove_css_class("preference-drag-preview");
            }
        });
        let row_for_drag_cancel = row.downgrade();
        source.connect_drag_cancel(move |_, _, _| {
            if let Some(row) = row_for_drag_cancel.upgrade() {
                row.remove_css_class("preference-drag-preview");
            }
            true
        });
        let source_id = entry.id.clone();
        source.connect_prepare(move |_, _, _| {
            Some(gtk::gdk::ContentProvider::for_value(&source_id.to_value()))
        });
        handle.add_controller(source);

        let action_group = gio::SimpleActionGroup::new();
        let move_up = gio::SimpleAction::new("move-up", None);
        move_up.set_enabled(entry_index > 0);
        {
            let state = state.clone();
            let changed = changed.clone();
            let list_weak = list.downgrade();
            let id = entry.id.clone();
            let tooltip = switch_tooltip.to_string();
            move_up.connect_activate(move |_, _| {
                let Some(list) = list_weak.upgrade() else {
                    return;
                };
                move_entry(&state, &changed, &id, -1);
                render_rows(&list, &state, &changed, &tooltip);
            });
        }
        action_group.add_action(&move_up);

        let move_down = gio::SimpleAction::new("move-down", None);
        move_down.set_enabled(entry_index + 1 < total);
        {
            let state = state.clone();
            let changed = changed.clone();
            let list_weak = list.downgrade();
            let id = entry.id.clone();
            let tooltip = switch_tooltip.to_string();
            move_down.connect_activate(move |_, _| {
                let Some(list) = list_weak.upgrade() else {
                    return;
                };
                move_entry(&state, &changed, &id, 1);
                render_rows(&list, &state, &changed, &tooltip);
            });
        }
        action_group.add_action(&move_down);
        menu.insert_action_group("row", Some(&action_group));

        let target = gtk::DropTarget::new(String::static_type(), gtk::gdk::DragAction::MOVE);
        {
            let state = state.clone();
            let changed = changed.clone();
            let list_weak = list.downgrade();
            let tooltip = switch_tooltip.to_string();
            let target_id = entry.id.clone();
            target.connect_drop(move |_, value, _, _| {
                let Ok(source_id) = value.get::<String>() else {
                    return false;
                };
                if source_id == target_id {
                    return true;
                }
                let Some(list) = list_weak.upgrade() else {
                    return false;
                };
                {
                    let mut entries = state.borrow_mut();
                    let Some(source_index) = entries.iter().position(|entry| entry.id == source_id)
                    else {
                        return false;
                    };
                    let item = entries.remove(source_index);
                    let target_index = entries
                        .iter()
                        .position(|entry| entry.id == target_id)
                        .unwrap_or(entries.len());
                    let insert_index = if source_index <= target_index {
                        target_index + 1
                    } else {
                        target_index
                    };
                    entries.insert(insert_index, item);
                }
                notify_changed(&state, &changed);
                render_rows(&list, &state, &changed, &tooltip);
                true
            });
        }
        row.add_controller(target);

        list.append(&row);
    }
}

fn add_end_drop_target(
    end_drop_zone: &gtk::Box,
    list: &gtk::ListBox,
    state: &Rc<RefCell<Vec<PreferenceEntry>>>,
    changed: &PreferencesChanged,
    switch_tooltip: &str,
) {
    let target = gtk::DropTarget::new(String::static_type(), gtk::gdk::DragAction::MOVE);
    let state = state.clone();
    let changed = changed.clone();
    let list_weak = list.downgrade();
    let switch_tooltip = switch_tooltip.to_string();
    target.connect_drop(move |_, value, _, _| {
        let Ok(source_id) = value.get::<String>() else {
            return false;
        };
        let Some(list) = list_weak.upgrade() else {
            return false;
        };
        {
            let mut entries = state.borrow_mut();
            let Some(source_index) = entries.iter().position(|entry| entry.id == source_id) else {
                return false;
            };
            let item = entries.remove(source_index);
            entries.push(item);
        }
        notify_changed(&state, &changed);
        render_rows(&list, &state, &changed, &switch_tooltip);
        true
    });
    end_drop_zone.add_controller(target);
}

fn move_entry(
    state: &Rc<RefCell<Vec<PreferenceEntry>>>,
    changed: &PreferencesChanged,
    id: &str,
    offset: isize,
) {
    {
        let mut entries = state.borrow_mut();
        let Some(index) = entries.iter().position(|entry| entry.id == id) else {
            return;
        };
        let target = index as isize + offset;
        if !(0..entries.len() as isize).contains(&target) {
            return;
        }
        entries.swap(index, target as usize);
    }
    notify_changed(state, changed);
}

fn notify_changed(state: &Rc<RefCell<Vec<PreferenceEntry>>>, changed: &PreferencesChanged) {
    let entries = state.borrow();
    let order = entries.iter().map(|entry| entry.id.clone()).collect();
    let hidden = entries
        .iter()
        .filter(|entry| !entry.visible)
        .map(|entry| entry.id.clone())
        .collect();
    changed(order, hidden);
}
