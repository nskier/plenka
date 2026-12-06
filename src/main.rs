pub mod api;
pub mod config;
pub mod playback;
pub mod ui;

use adw::glib;
use adw::prelude::*;

fn main() -> glib::ExitCode {
    let app = adw::Application::builder()
        .application_id("com.nskier.plenka")
        .build();

    app.connect_activate(ui::app::register_views);
    app.run()
}
