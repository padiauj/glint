//! Self-update from GitHub releases (macOS).
//!
//! The running app checks the latest release shortly after launch and then
//! every few hours. When the release is newer than this build, it downloads
//! `Glint-macos.zip`, checks it is signed with Glint's Developer ID, copies the new bundle
//! contents next to the old ones and swaps the two `Contents` folders in one
//! atomic rename. The running process keeps its old, already-open files; the
//! next launch runs the new version. Same model as atto: install in the
//! background, pick it up on restart.
//!
//! Updates are off when the app does not run from an `.app` bundle (for
//! example `cargo run`) or when `GLINT_NO_UPDATE` is set. `GLINT_UPDATE_URL`
//! replaces the "latest release" API URL, for forks and for testing.

/// Where the update is, as the UI shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    /// Checking, up to date, or waiting to retry after a failure.
    Idle,
    /// Downloading and installing this version.
    Installing(String),
    /// This version is installed and runs on the next launch.
    Ready(String),
}

#[cfg(target_os = "macos")]
pub use macos::Updater;

#[cfg(not(target_os = "macos"))]
pub struct Updater;

#[cfg(not(target_os = "macos"))]
impl Updater {
    pub fn start(_ctx: eframe::egui::Context) -> Option<Self> {
        None
    }
    pub fn status(&self) -> UpdateStatus {
        UpdateStatus::Idle
    }
    pub fn relaunch(&self, _ctx: &eframe::egui::Context) {}
}

#[cfg(target_os = "macos")]
mod macos {
    use super::UpdateStatus;
    use eframe::egui;
    use parking_lot::Mutex;
    use std::ffi::CString;
    use std::fs::File;
    use std::io;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;

    const LATEST_RELEASE: &str = "https://api.github.com/repos/padiauj/glint/releases/latest";
    const ASSET: &str = "Glint-macos.zip";
    /// Only code signed with this team's Developer ID certificate is installed,
    /// so a release on GitHub alone is not enough to get code onto a machine.
    const TEAM_ID: &str = "3GBF25B7VM";
    const FIRST_CHECK: Duration = Duration::from_secs(10);
    const CHECK_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

    pub struct Updater {
        status: Arc<Mutex<UpdateStatus>>,
        bundle: PathBuf,
        /// Held for the life of the process, see [`update_lock`].
        _lock: File,
    }

    impl Updater {
        /// Start checking for updates in the background, if this build can update itself.
        pub fn start(ctx: egui::Context) -> Option<Self> {
            if std::env::var_os("GLINT_NO_UPDATE").is_some() {
                return None;
            }
            let bundle = running_bundle()?;
            let _lock = update_lock()?;
            let status = Arc::new(Mutex::new(UpdateStatus::Idle));
            let (thread_status, thread_bundle) = (Arc::clone(&status), bundle.clone());
            std::thread::spawn(move || run(&thread_bundle, &thread_status, &ctx));
            Some(Self { status, bundle, _lock })
        }

        pub fn status(&self) -> UpdateStatus {
            self.status.lock().clone()
        }

        /// Quit, and open the app again once this process has exited.
        pub fn relaunch(&self, ctx: &egui::Context) {
            let script = format!(
                "while kill -0 {} 2>/dev/null; do sleep 0.2; done; exec /usr/bin/open \"$0\"",
                std::process::id()
            );
            match Command::new("/bin/sh").arg("-c").arg(script).arg(&self.bundle).spawn() {
                Ok(_) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                Err(e) => tracing::warn!(error = %e, "Cannot relaunch Glint"),
            }
        }
    }

    /// The `.app` this process runs from (`<bundle>/Contents/MacOS/<exe>`), if
    /// we may replace it. An app opened straight from a download runs from a
    /// read-only, translocated copy.
    fn running_bundle() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
        let bundle = exe.parent()?.parent()?.parent()?;
        if bundle.extension()? != "app" || bundle.to_string_lossy().contains("/AppTranslocation/") {
            return None;
        }
        let path = CString::new(bundle.as_os_str().as_bytes()).ok()?;
        // SAFETY: `path` is a valid NUL-terminated string that outlives the call.
        (unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0).then(|| bundle.to_path_buf())
    }

    /// One updater per user: Glint can run more than once (`open -n`, the
    /// command line), and two installs into one bundle would clobber each
    /// other's staged copy. The lock lasts as long as the returned file.
    fn update_lock() -> Option<File> {
        let dir = directories::BaseDirs::new()?.cache_dir().join("Glint");
        std::fs::create_dir_all(&dir).ok()?;
        let file = File::create(dir.join("update.lock")).ok()?;
        // SAFETY: flock on a file descriptor we own.
        (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0).then_some(file)
    }

    fn run(bundle: &Path, status: &Mutex<UpdateStatus>, ctx: &egui::Context) {
        // Left over from the last swap (the previous version) or a failed copy.
        let _ = std::fs::remove_dir_all(bundle.join("Contents.new"));
        let set = |s: UpdateStatus| {
            *status.lock() = s;
            ctx.request_repaint();
        };
        std::thread::sleep(FIRST_CHECK);
        loop {
            match newer_release() {
                Ok(Some(release)) => {
                    tracing::info!(version = %release.version, "Installing update");
                    set(UpdateStatus::Installing(release.version.to_string()));
                    match install(bundle, &release.zip_url) {
                        Ok(()) => {
                            tracing::info!(version = %release.version, "Update installed; it runs on the next launch");
                            set(UpdateStatus::Ready(release.version.to_string()));
                            return;
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "Update failed");
                            set(UpdateStatus::Idle);
                        }
                    }
                }
                Ok(None) => tracing::debug!("Glint is up to date"),
                Err(e) => tracing::warn!(error = %e, "Update check failed"),
            }
            std::thread::sleep(CHECK_EVERY);
        }
    }

    struct Release {
        version: semver::Version,
        zip_url: String,
    }

    #[derive(serde::Deserialize)]
    struct GithubRelease {
        tag_name: String,
        assets: Vec<GithubAsset>,
    }

    #[derive(serde::Deserialize)]
    struct GithubAsset {
        name: String,
        browser_download_url: String,
    }

    /// The latest release, if it is newer than this build.
    fn newer_release() -> io::Result<Option<Release>> {
        let url = std::env::var("GLINT_UPDATE_URL").unwrap_or_else(|_| LATEST_RELEASE.to_string());
        let body = output(curl().args(["--max-time", "30", "-H", "Accept: application/vnd.github+json"]).arg(url))?;
        let release: GithubRelease = serde_json::from_slice(&body).map_err(invalid)?;
        let version = semver::Version::parse(release.tag_name.trim_start_matches('v')).map_err(invalid)?;
        let current = semver::Version::parse(env!("CARGO_PKG_VERSION")).map_err(invalid)?;
        if version <= current {
            return Ok(None);
        }
        let asset = release
            .assets
            .into_iter()
            .find(|a| a.name == ASSET)
            .ok_or_else(|| invalid(format!("release {} has no {ASSET}", release.tag_name)))?;
        Ok(Some(Release { version, zip_url: asset.browser_download_url }))
    }

    /// Download the release and swap it into `bundle`.
    fn install(bundle: &Path, zip_url: &str) -> io::Result<()> {
        let work = directories::BaseDirs::new()
            .map(|d| d.cache_dir().join("Glint/update"))
            .ok_or_else(|| invalid("no cache directory"))?;
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work)?;
        let result = (|| {
            let zip = work.join(ASSET);
            output(curl().args(["--max-time", "900", "-o"]).arg(&zip).arg(zip_url))?;
            let unpacked = work.join("unpacked");
            output(Command::new("/usr/bin/ditto").args(["-x", "-k"]).arg(&zip).arg(&unpacked))?;
            let new_bundle = unpacked.join("Glint.app");
            // A broken download, or one signed by anyone else, fails here: the
            // signature seals every file and names the team that made it.
            let requirement = format!(
                "=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] exists \
                 and certificate leaf[field.1.2.840.113635.100.6.1.13] exists \
                 and certificate leaf[subject.OU] = \"{TEAM_ID}\""
            );
            output(
                Command::new("/usr/bin/codesign")
                    .args(["--verify", "--deep", "--strict", "-R"])
                    .arg(requirement)
                    .arg(&new_bundle),
            )?;

            // Copy into the bundle first, so the swap below is a rename on one volume.
            let staged = bundle.join("Contents.new");
            let _ = std::fs::remove_dir_all(&staged);
            output(Command::new("/usr/bin/ditto").arg(new_bundle.join("Contents")).arg(&staged))?;
            swap(&staged, &bundle.join("Contents"))?;
            // `staged` now holds the old version. This process keeps the files it
            // has open; anything left in the bundle root would break its seal.
            let _ = std::fs::remove_dir_all(&staged);
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&work);
        result
    }

    /// Exchange two paths in one atomic step, so the bundle is never half-replaced.
    fn swap(a: &Path, b: &Path) -> io::Result<()> {
        let a = CString::new(a.as_os_str().as_bytes()).map_err(invalid)?;
        let b = CString::new(b.as_os_str().as_bytes()).map_err(invalid)?;
        // SAFETY: both arguments are valid NUL-terminated strings that outlive the call.
        if unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_SWAP) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn curl() -> Command {
        let mut c = Command::new("/usr/bin/curl");
        c.args(["-fsSL", "-A", concat!("glint/", env!("CARGO_PKG_VERSION"))]);
        c
    }

    /// Run a command; its stdout on success, its stderr as the error otherwise.
    fn output(cmd: &mut Command) -> io::Result<Vec<u8>> {
        let out = cmd.output()?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let program = cmd.get_program().to_string_lossy().into_owned();
        Err(io::Error::other(format!(
            "{program} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }

    fn invalid(e: impl ToString) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, e.to_string())
    }
}
