pub mod api;
pub mod config;
pub mod playback;
pub mod ui;

use adw::glib;
use adw::prelude::*;

#[cfg(not(test))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(not(test))]
fn configure_allocator() {
    // Keep desktop RSS lean after bursty JSON/image loads while still allowing
    // `MIMALLOC_*` environment overrides.
    // SAFETY: `mi_option_set_default` is a thread-safe mimalloc configuration FFI call.
    unsafe {
        mimalloc::sys::mi_option_set_default(mimalloc::sys::mi_option_purge_delay, 0);
        mimalloc::sys::mi_option_set_default(mimalloc::sys::mi_option_arena_eager_commit, 0);
    }
}

fn main() -> glib::ExitCode {
    #[cfg(not(test))]
    configure_allocator();

    let app = adw::Application::builder()
        .application_id("com.nskier.plenka")
        .build();

    app.connect_activate(ui::app::register_views);
    app.run()
}
