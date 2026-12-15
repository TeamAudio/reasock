mod api;
mod audition;
mod bridge;
mod collection;
mod config;
mod discovery;
mod docs;
mod edit;
mod events;
mod log;
mod lua;
mod model;
mod protocol;
mod server;
mod types;

use crate::log::log;
use reaper_low::PluginContext;
use reaper_macros::reaper_extension_plugin;
use reaper_medium::{Reaper, ReaperSession};
use std::error::Error;
use std::sync::mpsc;

#[reaper_extension_plugin]
fn plugin_main(context: PluginContext) -> Result<(), Box<dyn Error>> {
    let mut session = ReaperSession::load(context);
    let _ = Reaper::make_available_globally(session.reaper().clone());

    let (inbox_sender, inbox) = mpsc::channel();
    let port = server::start(inbox_sender)?;

    session.plugin_register_add_hook_command::<bridge::Hook>()?;
    session.plugin_register_add_hook_command_2::<bridge::Hook>()?;
    session.plugin_register_add_toggle_action::<bridge::Toggles>()?;
    session.plugin_register_add_timer(bridge::on_timer)?;
    session.plugin_register_add_at_exit(on_exit)?;
    lua::register(&mut session)?;

    let reaper_version = model::reaper_version();
    let instance = discovery::write(port, &reaper_version)?;
    bridge::init(inbox, session);

    log!(
        "ReaSock {} loaded in REAPER {reaper_version}; listening on 127.0.0.1:{port}; announced at {}",
        env!("CARGO_PKG_VERSION"),
        instance.display()
    );
    Ok(())
}

/// REAPER calls this as it exits. A panic can't unwind out of an `extern "C"`
/// function: it would abort REAPER, so it's caught and logged here.
extern "C" fn on_exit() {
    let result = std::panic::catch_unwind(|| {
        discovery::remove();
        bridge::shutdown();
        let closed = server::wait_for_connections(std::time::Duration::from_millis(300));
        log!("REAPER exiting; connections closed cleanly: {closed}");
    });
    if result.is_err() {
        log!("panic while REAPER was exiting");
    }
}
