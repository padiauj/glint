//! Following a volume's changes through FSEvents.
//!
//! FSEvents keeps a persistent, system-wide log of changes, numbered by event
//! id, so a watcher can resume from the last id it processed, even across
//! reboots. Each event carries the inode (file id) of the item it is about.
//!
//! The log coalesces: replayed history keeps roughly one event per path, and
//! a deleted folder may be reported without its contents. So events are not
//! applied as instructions. Each one only names an inode to look at again:
//! if it still exists, its current name and parent are reported (an upsert,
//! sent as a rename); if not, it is reported deleted. Applying that is
//! idempotent and independent of event order and flags.

use crate::attrs;
use crate::sys::*;
use core_foundation_sys::array::{kCFTypeArrayCallBacks, CFArrayCreate, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation_sys::base::{CFRelease, CFTypeRef};
use core_foundation_sys::dictionary::{CFDictionaryGetValue, CFDictionaryRef};
use core_foundation_sys::number::{kCFNumberSInt64Type, CFNumberGetValue, CFNumberRef};
use core_foundation_sys::string::{kCFStringEncodingUTF8, CFStringCreateWithBytes, CFStringRef};
use core_foundation_sys::uuid::CFUUIDGetUUIDBytes;
use glint_core::backend::{ChangeHandler, JournalState};
use glint_core::{ChangeEvent, FileId, VolumeId};
use std::collections::HashSet;
use std::ffi::c_void;
use std::sync::Arc;
use tracing::{debug, error};

/// Seconds FSEvents waits to batch events before calling back.
const LATENCY: f64 = 0.2;

/// Identity of a device's FSEvents history. It changes when the history is
/// discarded (e.g. the volume was erased or its log deleted), after which the
/// event ids saved for it mean nothing.
pub fn history_id(dev: i32) -> Option<u64> {
    // SAFETY: returns a +1 CFUUID or null.
    let uuid = unsafe { FSEventsCopyUUIDForDevice(dev as libc::dev_t) };
    if uuid.is_null() {
        return None;
    }
    let bytes = unsafe { CFUUIDGetUUIDBytes(uuid) };
    unsafe { CFRelease(uuid as CFTypeRef) };
    let b = [
        bytes.byte0, bytes.byte1, bytes.byte2, bytes.byte3, bytes.byte4, bytes.byte5, bytes.byte6, bytes.byte7,
        bytes.byte8, bytes.byte9, bytes.byte10, bytes.byte11, bytes.byte12, bytes.byte13, bytes.byte14, bytes.byte15,
    ];
    let (hi, lo) = b.split_at(8);
    Some(u64::from_le_bytes(hi.try_into().ok()?) ^ u64::from_le_bytes(lo.try_into().ok()?))
}

/// Where the log is now: watching from here misses nothing that happens later.
pub fn current_position(dev: i32) -> Option<JournalState> {
    let id = history_id(dev)?;
    // SAFETY: no arguments.
    let now = unsafe { FSEventsGetCurrentEventId() };
    Some(JournalState::new(id, now as i64))
}

fn cf_string(s: &str) -> CFStringRef {
    // SAFETY: valid UTF-8 bytes; returns a +1 string.
    unsafe { CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as _, kCFStringEncodingUTF8, 0) }
}

/// What the callback needs. Owned by the [`Watcher`].
struct Context {
    volume: VolumeId,
    dev: i32,
    /// Inodes never reported: folders that stand at a firmlink.
    ignore: HashSet<u64>,
    handler: Arc<dyn ChangeHandler>,
    file_id_key: CFStringRef,
}

/// A running FSEvents stream; dropping it stops the stream.
pub struct Watcher {
    stream: FSEventStreamRef,
    queue: dispatch_queue_t,
    context: *mut Context,
}

// SAFETY: the raw handles are only used again in `drop`, after the stream
// has been stopped; FSEvents and libdispatch objects are thread-safe.
unsafe impl Send for Watcher {}

impl Watcher {
    /// Watch `mount` (device `dev`), replaying history after `since` if given.
    pub fn start(
        volume: VolumeId,
        mount: &str,
        dev: i32,
        since: Option<u64>,
        ignore: HashSet<u64>,
        handler: Arc<dyn ChangeHandler>,
    ) -> anyhow::Result<Watcher> {
        let context = Box::into_raw(Box::new(Context {
            volume,
            dev,
            ignore,
            handler,
            file_id_key: cf_string("fileID"),
        }));
        let mut cf_context = FSEventStreamContext {
            version: 0,
            info: context.cast(),
            retain: std::ptr::null(),
            release: std::ptr::null(),
            copy_description: std::ptr::null(),
        };
        let flags = kFSEventStreamCreateFlagUseCFTypes
            | kFSEventStreamCreateFlagUseExtendedData
            | kFSEventStreamCreateFlagFileEvents
            | kFSEventStreamCreateFlagNoDefer
            | kFSEventStreamCreateFlagFullHistory;

        // SAFETY: arguments are valid for the calls; the context outlives the
        // stream (it is freed in `drop`, after the stream is invalidated).
        unsafe {
            let path = cf_string(mount);
            let paths = CFArrayCreate(std::ptr::null(), [path as *const c_void].as_ptr(), 1, &kCFTypeArrayCallBacks);
            let stream = FSEventStreamCreate(
                std::ptr::null(),
                callback,
                &mut cf_context,
                paths,
                since.unwrap_or(kFSEventStreamEventIdSinceNow),
                LATENCY,
                flags,
            );
            CFRelease(paths as CFTypeRef);
            CFRelease(path as CFTypeRef);
            if stream.is_null() {
                drop_context(context);
                anyhow::bail!("cannot create an FSEvents stream for {mount}");
            }
            let queue = dispatch_queue_create(b"glint.fsevents\0".as_ptr().cast(), std::ptr::null_mut());
            FSEventStreamSetDispatchQueue(stream, queue);
            let watcher = Watcher { stream, queue, context };
            if FSEventStreamStart(stream) == 0 {
                anyhow::bail!("cannot start the FSEvents stream for {mount}");
            }
            Ok(watcher)
        }
    }
}

extern "C" fn drain(_: *mut c_void) {}

unsafe fn drop_context(context: *mut Context) {
    let context = Box::from_raw(context);
    CFRelease(context.file_id_key as CFTypeRef);
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // SAFETY: each handle is valid and released exactly once. Once the
        // stream is invalidated no new callbacks are queued; running an empty
        // block on the serial queue waits out any callback still in progress.
        unsafe {
            FSEventStreamStop(self.stream);
            FSEventStreamInvalidate(self.stream);
            dispatch_sync_f(self.queue, std::ptr::null_mut(), drain);
            FSEventStreamRelease(self.stream);
            dispatch_release(self.queue);
            drop_context(self.context);
        }
    }
}

extern "C" fn callback(
    _stream: FSEventStreamRef,
    info: *mut c_void,
    count: libc::size_t,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const FSEventStreamEventId,
) {
    // SAFETY: FSEvents passes our context and `count` flags, ids and (with
    // UseExtendedData) dictionaries.
    let context = unsafe { &*(info as *const Context) };
    let flags = unsafe { std::slice::from_raw_parts(flags, count) };
    let ids = unsafe { std::slice::from_raw_parts(ids, count) };
    let file_id = |i: usize| -> Option<u64> {
        let dict = unsafe { CFArrayGetValueAtIndex(paths as CFArrayRef, i as _) } as CFDictionaryRef;
        let number = unsafe { CFDictionaryGetValue(dict, context.file_id_key.cast()) } as CFNumberRef;
        let mut id: i64 = 0;
        (!number.is_null() && unsafe { CFNumberGetValue(number, kCFNumberSInt64Type, (&mut id as *mut i64).cast()) })
            .then_some(id as u64)
    };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(context, flags, ids, file_id)));
    if result.is_err() {
        error!(volume = %context.volume, "FSEvents callback panicked");
    }
}

fn handle(context: &Context, flags: &[u32], ids: &[u64], file_id: impl Fn(usize) -> Option<u64>) {
    const LOST: u32 = kFSEventStreamEventFlagMustScanSubDirs
        | kFSEventStreamEventFlagUserDropped
        | kFSEventStreamEventFlagKernelDropped
        | kFSEventStreamEventFlagEventIdsWrapped;
    const NOT_ABOUT_AN_ITEM: u32 = kFSEventStreamEventFlagHistoryDone
        | kFSEventStreamEventFlagRootChanged
        | kFSEventStreamEventFlagMount
        | kFSEventStreamEventFlagUnmount;

    let mut seen = HashSet::new();
    let mut lost = None;
    for (i, (&flag, &event)) in flags.iter().zip(ids).enumerate() {
        if flag & LOST != 0 {
            lost = Some(format!("FSEvents dropped events (flags {flag:#x})"));
        } else if flag & NOT_ABOUT_AN_ITEM == 0 {
            if let Some(id) = file_id(i).filter(|id| seen.insert(*id)) {
                reconcile(context, id, event);
            }
        }
    }
    if let Some(reason) = lost {
        context.handler.on_journal_reset(context.volume.clone(), reason);
    }
    if let Some(&last) = ids.last() {
        context.handler.on_position(context.volume.clone(), last as i64);
    }
}

/// Report the current state of inode `id`.
fn reconcile(context: &Context, id: u64, event: u64) {
    if context.ignore.contains(&id) {
        return;
    }
    let (volume, sequence) = (context.volume.clone(), event as i64);
    let change = match attrs::lookup_id(context.dev, id) {
        Ok(Some(e)) if e.is_volume_root() => return,
        Ok(Some(e)) => {
            let parent = Some(FileId::new(e.parent));
            ChangeEvent::renamed(volume, FileId::new(id), parent, e.name.clone(), e.name, parent, e.is_dir, sequence)
        }
        Ok(None) => ChangeEvent::deleted(volume, FileId::new(id), None, String::new(), false, sequence),
        Err(e) => {
            debug!(volume = %context.volume, id, error = %e, "Cannot look up changed item");
            return;
        }
    };
    context.handler.on_change(change);
}
