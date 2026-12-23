//! The filesystem backend for the platform this is built for.

#[cfg(windows)]
pub use glint_backend_ntfs::{NtfsBackend as Backend, SizeProbe};

#[cfg(target_os = "macos")]
pub use glint_backend_macos::{MacBackend as Backend, SizeProbe};

#[cfg(not(any(windows, target_os = "macos")))]
compile_error!("Glint has filesystem backends for Windows (NTFS) and macOS only");
