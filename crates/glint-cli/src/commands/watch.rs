//! Watch command - keep the local index current in the foreground.

use crate::app::App;
use crate::daemon;
use glint_core::Config;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Run the watch command.
pub fn run(config: Config, local: bool, _foreground: bool) -> anyhow::Result<()> {
    let app = App::new(config, local)?;

    if app.remote.is_some() {
        println!("The Glint service is running and already keeps the index current.");
        println!("(Use --local to watch a private index instead.)");
        return Ok(());
    }

    println!("Watching for file changes. Press Ctrl+C to stop.");
    #[cfg(windows)]
    println!("Tip: 'glint service install' does this in the background, for every program.");
    println!();

    // Same loop the service runs, on the per-user index and without the pipe.
    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    crate::service::stop_on_ctrl_c(stop.clone());
    #[cfg(unix)]
    stop_on_sigint(stop.clone());
    daemon::run(app.index.clone(), app.backend.clone(), &app.config, None, stop)
}

/// Set `stop` when the user presses Ctrl+C.
#[cfg(unix)]
fn stop_on_sigint(stop: Arc<AtomicBool>) {
    use std::sync::atomic::Ordering;
    use std::sync::OnceLock;
    static STOP: OnceLock<Arc<AtomicBool>> = OnceLock::new();
    extern "C" fn on_sigint(_: libc::c_int) {
        if let Some(stop) = STOP.get() {
            stop.store(true, Ordering::SeqCst);
        }
    }
    if STOP.set(stop).is_ok() {
        // SAFETY: the handler only stores to an atomic.
        unsafe { libc::signal(libc::SIGINT, on_sigint as *const () as libc::sighandler_t) };
    }
}
