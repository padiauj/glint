//! Declarations for the system calls and frameworks `libc` does not cover.

#![allow(non_camel_case_types, non_upper_case_globals)]

use core_foundation_sys::array::CFArrayRef;
use core_foundation_sys::base::{Boolean, CFAllocatorRef, CFIndex};
use core_foundation_sys::date::CFTimeInterval;
use core_foundation_sys::uuid::CFUUIDRef;
use libc::{attrlist, c_char, c_int, c_uint, c_ulong, c_void, dev_t, size_t, timeval};

// ---- searchfs(2), from <sys/attr.h> ----

#[repr(C)]
pub struct fssearchblock {
    pub returnattrs: *mut attrlist,
    pub returnbuffer: *mut c_void,
    pub returnbuffersize: size_t,
    pub maxmatches: c_ulong,
    pub timelimit: timeval,
    pub searchparams1: *mut c_void,
    pub sizeofsearchparams1: size_t,
    pub searchparams2: *mut c_void,
    pub sizeofsearchparams2: size_t,
    pub searchattrs: attrlist,
}

#[repr(C, packed)]
pub struct searchstate {
    pub ss_union_flags: u32,
    pub ss_union_layer: u32,
    pub ss_fsstate: [u8; 548],
}

pub const SRCHFS_START: c_uint = 0x1;
pub const SRCHFS_MATCHPARTIALNAMES: c_uint = 0x2;
pub const SRCHFS_MATCHDIRS: c_uint = 0x4;
pub const SRCHFS_MATCHFILES: c_uint = 0x8;

/// `kTextEncodingMacUnicode | (kUnicodeUTF8Format << 8)`: names are UTF-8.
pub const SCRIPT_UTF8: c_uint = 0x0800_0103;

extern "C" {
    pub fn searchfs(
        path: *const c_char,
        block: *mut fssearchblock,
        matches: *mut c_ulong,
        scriptcode: c_uint,
        options: c_uint,
        state: *mut searchstate,
    ) -> c_int;
}

// ---- FSEvents, from <CoreServices/FSEvents.h> ----

pub type FSEventStreamRef = *mut c_void;
pub type FSEventStreamEventId = u64;
pub type FSEventStreamCallback = extern "C" fn(
    stream: FSEventStreamRef,
    info: *mut c_void,
    count: size_t,
    paths: *mut c_void,
    flags: *const u32,
    ids: *const FSEventStreamEventId,
);

#[repr(C)]
pub struct FSEventStreamContext {
    pub version: CFIndex,
    pub info: *mut c_void,
    pub retain: *const c_void,
    pub release: *const c_void,
    pub copy_description: *const c_void,
}

pub const kFSEventStreamEventIdSinceNow: FSEventStreamEventId = u64::MAX;

pub const kFSEventStreamCreateFlagUseCFTypes: u32 = 0x01;
pub const kFSEventStreamCreateFlagNoDefer: u32 = 0x02;
pub const kFSEventStreamCreateFlagFileEvents: u32 = 0x10;
pub const kFSEventStreamCreateFlagUseExtendedData: u32 = 0x40;
pub const kFSEventStreamCreateFlagFullHistory: u32 = 0x80;

pub const kFSEventStreamEventFlagMustScanSubDirs: u32 = 0x01;
pub const kFSEventStreamEventFlagUserDropped: u32 = 0x02;
pub const kFSEventStreamEventFlagKernelDropped: u32 = 0x04;
pub const kFSEventStreamEventFlagEventIdsWrapped: u32 = 0x08;
pub const kFSEventStreamEventFlagHistoryDone: u32 = 0x10;
pub const kFSEventStreamEventFlagRootChanged: u32 = 0x20;
pub const kFSEventStreamEventFlagMount: u32 = 0x40;
pub const kFSEventStreamEventFlagUnmount: u32 = 0x80;

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    pub fn FSEventStreamCreate(
        allocator: CFAllocatorRef,
        callback: FSEventStreamCallback,
        context: *mut FSEventStreamContext,
        paths: CFArrayRef,
        since: FSEventStreamEventId,
        latency: CFTimeInterval,
        flags: u32,
    ) -> FSEventStreamRef;
    pub fn FSEventStreamSetDispatchQueue(stream: FSEventStreamRef, queue: dispatch_queue_t);
    pub fn FSEventStreamStart(stream: FSEventStreamRef) -> Boolean;
    pub fn FSEventStreamStop(stream: FSEventStreamRef);
    pub fn FSEventStreamInvalidate(stream: FSEventStreamRef);
    pub fn FSEventStreamRelease(stream: FSEventStreamRef);
    pub fn FSEventsGetCurrentEventId() -> FSEventStreamEventId;
    pub fn FSEventsCopyUUIDForDevice(dev: dev_t) -> CFUUIDRef;
}

// ---- libdispatch ----

pub type dispatch_queue_t = *mut c_void;

extern "C" {
    pub fn dispatch_queue_create(label: *const c_char, attr: *mut c_void) -> dispatch_queue_t;
    pub fn dispatch_sync_f(queue: dispatch_queue_t, context: *mut c_void, work: extern "C" fn(*mut c_void));
    pub fn dispatch_release(object: *mut c_void);
}
