//! Against the real filesystem of the machine running the tests.

#![cfg(target_os = "macos")]

use glint_backend_macos::MacBackend;
use glint_core::backend::{ChangeHandlerMessage, ChannelChangeHandler};
use glint_core::{ChangeKind, FileSystemBackend, VolumeInfo};
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn volume(mount: &str) -> VolumeInfo {
    MacBackend::new().list_volumes().unwrap().into_iter().find(|v| v.mount_point == mount).unwrap()
}

#[test]
fn system_volume_scan_matches_the_filesystem() {
    let backend = MacBackend::new();
    let system = volume("/");
    assert!(!system.supports_change_journal);
    let records = backend.full_scan(&system, None).unwrap();
    assert!(records.len() > 100_000, "{} records", records.len());

    let finder = records.iter().find(|r| r.path == "/System/Library/CoreServices/Finder.app").unwrap();
    assert!(finder.is_dir);
    // Firmlink placeholders are left to the data volume.
    assert!(!records.iter().any(|r| r.path == "/Users" || r.path == "/Applications"));

    // Every path, id and size is what the filesystem reports for it.
    for r in records.iter().step_by(records.len() / 500) {
        let meta = std::fs::symlink_metadata(&r.path).unwrap_or_else(|e| panic!("{}: {e}", r.path));
        assert_eq!(meta.ino(), r.id.as_u64(), "{}", r.path);
        assert_eq!(meta.is_dir(), r.is_dir, "{}", r.path);
        if meta.is_file() {
            assert_eq!(r.size, Some(meta.len()), "{}", r.path);
        }
    }
}

/// Collects change events until `done` holds for what was collected.
fn collect(
    rx: &crossbeam_channel::Receiver<ChangeHandlerMessage>,
    done: impl Fn(&HashMap<u64, (ChangeKind, String)>) -> bool,
) -> HashMap<u64, (ChangeKind, String)> {
    let mut latest = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline && !done(&latest) {
        if let Ok(ChangeHandlerMessage::Change(e)) = rx.recv_timeout(Duration::from_millis(100)) {
            let name = e.new_name.clone().unwrap_or_default();
            latest.insert(e.file_id.as_u64(), (e.kind, name));
        }
    }
    latest
}

#[test]
fn changes_are_reported_live_and_replayed_from_history() {
    let backend = MacBackend::new();
    let data = volume("/System/Volumes/Data");
    let base = tempfile::tempdir_in(std::env::var("HOME").unwrap()).unwrap();

    // Live: a file is created, renamed, and its folder deleted.
    let (handler, rx) = ChannelChangeHandler::new();
    let watch = backend.watch_changes(data.clone(), Arc::new(handler)).unwrap();
    let dir = base.path().join("live");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), b"x").unwrap();
    let file = std::fs::metadata(dir.join("a.txt")).unwrap().ino();
    let dir_id = std::fs::metadata(&dir).unwrap().ino();
    std::fs::rename(dir.join("a.txt"), dir.join("b.txt")).unwrap();
    let seen = collect(&rx, |m| m.get(&file).is_some_and(|(_, n)| n == "b.txt"));
    assert_eq!(seen.get(&file).map(|(k, n)| (*k, n.as_str())), Some((ChangeKind::Renamed, "b.txt")));
    assert_eq!(seen.get(&dir_id).map(|(_, n)| n.as_str()), Some("live"));

    std::fs::remove_dir_all(&dir).unwrap();
    let seen = collect(&rx, |m| m.get(&dir_id).is_some_and(|(k, _)| *k == ChangeKind::Deleted));
    assert_eq!(seen.get(&dir_id).map(|(k, _)| *k), Some(ChangeKind::Deleted));
    drop(watch);

    // Replay: changes made while nothing was watching arrive on resume.
    let mut resumed = data.clone();
    resumed.journal_state = backend.get_journal_state(&data).unwrap();
    assert!(resumed.journal_state.is_some());
    std::fs::write(base.path().join("offline.txt"), b"y").unwrap();
    let offline = std::fs::metadata(base.path().join("offline.txt")).unwrap().ino();
    std::thread::sleep(Duration::from_secs(1));
    let (handler, rx) = ChannelChangeHandler::new();
    let _watch = backend.watch_changes(resumed, Arc::new(handler)).unwrap();
    let seen = collect(&rx, |m| m.contains_key(&offline));
    assert_eq!(seen.get(&offline).map(|(k, n)| (*k, n.as_str())), Some((ChangeKind::Renamed, "offline.txt")));
}

#[test]
fn hfs_volumes_are_listed_in_full() {
    // Needs an HFS+ volume (e.g. a mounted .dmg); skipped when there is none.
    let backend = MacBackend::new();
    let Some(hfs) = backend.list_volumes().unwrap().into_iter().find(|v| v.filesystem_type == "HFS+") else {
        eprintln!("no HFS+ volume mounted; skipping");
        return;
    };
    let records = backend.full_scan(&hfs, None).unwrap();
    let mut on_disk = 0;
    let mut stack = vec![std::path::PathBuf::from(&hfs.mount_point)];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            on_disk += 1;
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
            }
            assert!(records.iter().any(|r| r.path == entry.path().to_str().unwrap()), "{:?} missing", entry.path());
        }
    }
    assert_eq!(records.len(), on_disk);
}
