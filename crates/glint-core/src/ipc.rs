//! Talking to the Glint index service.
//!
//! The service (`glint service run`) keeps the index in memory, follows the
//! change journal, and answers queries over a local named pipe. Clients — the
//! CLI and the GUI — therefore get current results without loading or
//! maintaining an index of their own.
//!
//! The protocol is deliberately small: length-prefixed bincode frames, one
//! response per request, any number of requests per connection.
//!
//! The service runs with high privileges and the pipe is reachable by any
//! local user, so everything read from a connection is treated as untrusted:
//! frames are size-limited and decoded with a byte budget.

use crate::flat_engine::FlatEngine;
use crate::index::VolumeIndexState;
use crate::search::{QueryPlan, SearchQuery};
use crate::search_engine::{SearchEngine, SearchResult};
use crate::types::{FileRecord, IndexStats, VolumeId};
use bincode::Options;
use parking_lot::Mutex;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Bumped whenever the wire format changes.
pub const PROTOCOL_VERSION: u32 = 2;

/// Largest request a server accepts.
pub const MAX_REQUEST: usize = 1 << 20;
/// Largest response a client accepts.
pub const MAX_RESPONSE: usize = 512 << 20;
/// Most records returned for one search.
pub const MAX_RESULTS: usize = 200_000;

/// Name of the service's pipe (`GLINT_PIPE` overrides it, for testing).
pub fn pipe_name() -> String {
    std::env::var("GLINT_PIPE")
        .ok()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| format!(r"\\.\pipe\glint-index-v{PROTOCOL_VERSION}"))
}

/// Where the service keeps its index: machine-wide, not per-user.
pub fn service_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("GLINT_DATA_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    let base = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    base.join("glint")
}

/// A request to the service.
#[derive(Debug, Serialize, Deserialize)]
pub enum Request {
    /// Run a search and return up to `limit` records.
    Search { plan: QueryPlan, limit: u64 },
    /// Describe the index and what the service is doing.
    Status,
    /// Write the index to disk now and say where it is, so a client can load
    /// a snapshot (the disk usage view does this).
    Flush,
    /// Rescan every volume from scratch.
    Rescan,
}

/// The service's answer.
#[derive(Debug, Serialize, Deserialize)]
pub enum Response {
    Search { records: Vec<FileRecord>, total: u64 },
    Status(ServiceInfo),
    Flushed { data_dir: PathBuf, generation: u64 },
    Ok,
    Error(String),
}

/// What the service reports about itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceInfo {
    pub protocol: u32,
    pub stats: IndexStats,
    pub volumes: Vec<VolumeIndexState>,
    /// Fraction of files with a known size, per volume.
    pub size_coverage: Vec<f64>,
    /// Changes whenever the index does.
    pub generation: u64,
    /// Set while the service is busy with something long-running.
    pub activity: Option<String>,
}

fn codec(limit: usize) -> impl Options {
    bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(limit as u64)
}

/// Write one frame: `u32` little-endian length, then the bincode payload.
pub fn write_frame<T: Serialize>(w: &mut impl Write, value: &T) -> io::Result<()> {
    let bytes = codec(MAX_RESPONSE)
        .serialize(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let len = u32::try_from(bytes.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame too large"))?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&bytes)?;
    w.flush()
}

/// Read one frame of at most `max` bytes. `Ok(None)` means the peer hung up
/// cleanly between frames.
pub fn read_frame<T: DeserializeOwned>(r: &mut impl Read, max: usize) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if matches!(e.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe) => {
            return Ok(None)
        }
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame exceeds size limit"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    codec(len)
        .deserialize(&buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

// ---------------------------------------------------------------------------
// Server side
// ---------------------------------------------------------------------------

/// The parts of the service a request may need beyond the index itself.
pub trait ServiceHost: Send + Sync {
    /// What the service is busy with, if anything.
    fn activity(&self) -> Option<String>;
    /// Ask for a full rescan (performed asynchronously).
    fn request_rescan(&self);
}

/// Answer one request.
pub fn handle(engine: &FlatEngine, host: &dyn ServiceHost, request: Request) -> Response {
    match request {
        Request::Search { plan, limit } => match SearchQuery::from_plan(&plan) {
            Ok(query) => {
                let limit = usize::try_from(limit).unwrap_or(usize::MAX).min(MAX_RESULTS);
                let (results, total) = engine.search_counted(&query, limit);
                Response::Search {
                    records: results.into_iter().map(|r| r.record).collect(),
                    total: total as u64,
                }
            }
            Err(e) => Response::Error(e.to_string()),
        },
        Request::Status => Response::Status(ServiceInfo {
            protocol: PROTOCOL_VERSION,
            stats: engine.stats(),
            volumes: engine.volume_states(),
            size_coverage: engine.size_coverages(),
            generation: engine.generation(),
            activity: host.activity(),
        }),
        Request::Flush => match engine.save_if_dirty() {
            Ok(()) => Response::Flushed {
                data_dir: engine
                    .index_path()
                    .and_then(|p| p.parent())
                    .map(PathBuf::from)
                    .unwrap_or_default(),
                generation: engine.generation(),
            },
            Err(e) => Response::Error(format!("could not save index: {e}")),
        },
        Request::Rescan => {
            host.request_rescan();
            Response::Ok
        }
    }
}

/// Serve requests on one connection until the client disconnects.
pub fn serve_connection<S: Read + Write>(
    stream: &mut S,
    engine: &FlatEngine,
    host: &dyn ServiceHost,
) -> io::Result<()> {
    while let Some(request) = read_frame::<Request>(stream, MAX_REQUEST)? {
        write_frame(stream, &handle(engine, host, request))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Client side
// ---------------------------------------------------------------------------

/// One connection to the service.
pub struct Client {
    pipe: std::fs::File,
}

impl Client {
    /// Connect to the service. Fails quickly if it is not running.
    pub fn connect() -> io::Result<Self> {
        let name = pipe_name();
        let mut attempts = 0;
        loop {
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                // SECURITY_IDENTIFICATION: whoever owns the pipe may learn who
                // we are but must not be able to act as us.
                options.security_qos_flags(0x0001_0000);
            }
            match options.open(&name) {
                Ok(pipe) => return Ok(Client { pipe }),
                // ERROR_PIPE_BUSY: the server is between two instances.
                Err(e) if e.raw_os_error() == Some(231) && attempts < 40 => {
                    attempts += 1;
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Send a request and wait for the response.
    pub fn call(&mut self, request: &Request) -> io::Result<Response> {
        write_frame(&mut self.pipe, request)?;
        read_frame(&mut self.pipe, MAX_RESPONSE)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "service closed the connection"))
    }
}

/// A [`SearchEngine`] backed by the running service.
pub struct RemoteEngine {
    client: Mutex<Option<Client>>,
    info: Mutex<Option<(Instant, ServiceInfo)>>,
    /// Set once a background thread keeps `info` fresh; from then on status
    /// queries never touch the pipe on the caller's thread.
    polled: std::sync::atomic::AtomicBool,
}

impl RemoteEngine {
    /// Connect to the service, if one is running and speaks our protocol.
    pub fn connect() -> Option<Self> {
        let engine = RemoteEngine {
            client: Mutex::new(Some(Client::connect().ok()?)),
            info: Mutex::new(None),
            polled: std::sync::atomic::AtomicBool::new(false),
        };
        (engine.info()?.protocol == PROTOCOL_VERSION).then_some(engine)
    }

    /// Send a request, reconnecting once if the connection has gone stale
    /// (for example because the service was restarted).
    pub fn call(&self, request: &Request) -> io::Result<Response> {
        let mut slot = self.client.lock();
        for attempt in 0..2 {
            if slot.is_none() {
                *slot = Some(Client::connect()?);
            }
            match slot.as_mut().unwrap().call(request) {
                Ok(response) => return Ok(response),
                Err(e) => {
                    *slot = None;
                    if attempt == 1 {
                        return Err(e);
                    }
                }
            }
        }
        unreachable!()
    }

    /// Service status.
    ///
    /// Normally this asks the service (with a short cache). After
    /// [`RemoteEngine::start_polling`] it only returns the latest polled
    /// value, so it is safe to call from a UI thread every frame.
    pub fn info(&self) -> Option<ServiceInfo> {
        use std::sync::atomic::Ordering;
        if self.polled.load(Ordering::Relaxed) {
            return self.info.lock().as_ref().map(|(_, info)| info.clone());
        }
        if let Some((at, info)) = self.info.lock().as_ref() {
            if at.elapsed() < Duration::from_millis(400) {
                return Some(info.clone());
            }
        }
        self.fetch_info()
    }

    /// Ask the service for its status and remember the answer.
    fn fetch_info(&self) -> Option<ServiceInfo> {
        // Note: the cache lock is not held across the pipe round trip.
        let fresh = match self.call(&Request::Status) {
            Ok(Response::Status(info)) => Some(info),
            _ => None,
        };
        *self.info.lock() = fresh.clone().map(|info| (Instant::now(), info));
        fresh
    }

    /// Keep the status fresh from a background thread, calling `on_change`
    /// whenever it changes (e.g. to repaint a UI). The thread ends when the
    /// engine is dropped.
    pub fn start_polling(self: &std::sync::Arc<Self>, on_change: impl Fn() + Send + 'static) {
        use std::sync::atomic::Ordering;
        if self.polled.swap(true, Ordering::Relaxed) {
            return;
        }
        let weak = std::sync::Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("glint-service-poll".into()).spawn(move || {
            let mut last: Option<(u64, Option<String>)> = None;
            loop {
                let Some(engine) = weak.upgrade() else { break };
                let now = engine.fetch_info().map(|i| (i.generation, i.activity));
                drop(engine);
                if now != last {
                    last = now;
                    on_change();
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        });
    }

    /// Whether the service currently answers.
    pub fn is_alive(&self) -> bool {
        self.info().is_some()
    }

    /// Search, returning up to `limit` records plus the total match count.
    pub fn search_counted(&self, query: &SearchQuery, limit: usize) -> io::Result<(Vec<SearchResult>, usize)> {
        let request = Request::Search {
            plan: query.plan().clone(),
            limit: limit.min(MAX_RESULTS) as u64,
        };
        match self.call(&request)? {
            Response::Search { records, total } => Ok((
                records
                    .into_iter()
                    .map(|mut r| {
                        r.init_cache();
                        SearchResult::new(r, 0)
                    })
                    .collect(),
                total as usize,
            )),
            Response::Error(e) => Err(io::Error::new(io::ErrorKind::InvalidInput, e)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected response")),
        }
    }

    /// Have the service write its index to disk; returns the directory.
    pub fn flush(&self) -> io::Result<PathBuf> {
        match self.call(&Request::Flush)? {
            Response::Flushed { data_dir, .. } => Ok(data_dir),
            Response::Error(e) => Err(io::Error::new(io::ErrorKind::Other, e)),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected response")),
        }
    }

    /// Ask the service to rescan all volumes.
    pub fn rescan(&self) -> io::Result<()> {
        self.call(&Request::Rescan).map(|_| ())
    }
}

impl SearchEngine for RemoteEngine {
    fn add_volume_records(&self, _volume: &crate::backend::VolumeInfo, _records: Vec<FileRecord>) {
        // The service owns the index; clients never write to it.
    }

    fn apply_change(&self, _event: crate::backend::ChangeEvent) {}

    fn search(&self, query: &SearchQuery) -> Vec<SearchResult> {
        self.search_limited(query, MAX_RESULTS)
    }

    fn search_limited(&self, query: &SearchQuery, limit: usize) -> Vec<SearchResult> {
        if limit == 0 {
            return Vec::new();
        }
        match self.search_counted(query, limit) {
            Ok((results, _)) => results,
            Err(e) => {
                tracing::warn!(error = %e, "Search via service failed");
                Vec::new()
            }
        }
    }

    fn stats(&self) -> IndexStats {
        self.info().map(|i| i.stats).unwrap_or_default()
    }

    fn volume_states(&self) -> Vec<VolumeIndexState> {
        self.info().map(|i| i.volumes).unwrap_or_default()
    }

    fn mark_needs_rescan(&self, _volume_id: &VolumeId, _reason: &str) {}

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::VolumeInfo;
    use crate::search::parse_query;
    use crate::types::FileId;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct Host(AtomicBool);

    impl ServiceHost for Host {
        fn activity(&self) -> Option<String> {
            Some("testing".into())
        }
        fn request_rescan(&self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn engine() -> FlatEngine {
        let e = FlatEngine::new();
        let v = VolumeInfo::new(VolumeId::new("V"), "C:\\", "NTFS");
        let rec = |id, name: &str, dir| {
            FileRecord::new(FileId::new(id), Some(FileId::new(5)), VolumeId::new("V"), name.into(), format!("C:\\{name}"), dir)
        };
        e.add_volume_records(&v, vec![rec(10, "Readme.md", false), rec(11, "src", true), rec(12, "main.rs", false)]);
        e
    }

    /// Run a whole client conversation against `serve_connection` in memory.
    fn converse(requests: &[Request]) -> (Vec<Response>, Host) {
        struct Duplex {
            input: io::Cursor<Vec<u8>>,
            output: Vec<u8>,
        }
        impl Read for Duplex {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.input.read(buf)
            }
        }
        impl Write for Duplex {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.output.write(buf)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut input = Vec::new();
        for r in requests {
            write_frame(&mut input, r).unwrap();
        }
        let host = Host::default();
        let mut stream = Duplex { input: io::Cursor::new(input), output: Vec::new() };
        serve_connection(&mut stream, &engine(), &host).unwrap();
        let mut out = io::Cursor::new(stream.output);
        let mut responses = Vec::new();
        while let Some(r) = read_frame::<Response>(&mut out, MAX_RESPONSE).unwrap() {
            responses.push(r);
        }
        (responses, host)
    }

    #[test]
    fn search_status_and_rescan_round_trip() {
        let plan = |q: &str| parse_query(q).unwrap().plan().clone();
        let (responses, host) = converse(&[
            Request::Search { plan: plan("r"), limit: 10 },
            Request::Search { plan: plan("*.rs file:"), limit: 10 },
            Request::Search { plan: plan(""), limit: 1 },
            Request::Status,
            Request::Rescan,
        ]);
        assert_eq!(responses.len(), 5);
        match &responses[0] {
            Response::Search { records, total } => {
                assert_eq!(*total, 3);
                assert_eq!(records[0].path, "C:\\Readme.md");
            }
            other => panic!("{other:?}"),
        }
        match &responses[1] {
            Response::Search { records, total } => {
                assert_eq!((*total, records[0].name.as_str()), (1, "main.rs"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(&responses[2], Response::Search { records, total: 3 } if records.len() == 1));
        match &responses[3] {
            Response::Status(info) => {
                assert_eq!(info.stats.total_entries(), 3);
                assert_eq!(info.volumes.len(), 1);
                assert_eq!(info.activity.as_deref(), Some("testing"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(responses[4], Response::Ok));
        assert!(host.0.load(Ordering::SeqCst));
    }

    #[test]
    fn invalid_pattern_is_an_error_not_a_crash() {
        let mut plan = parse_query("x").unwrap().plan().clone();
        plan.kind = crate::search::QueryKind::Regex;
        plan.pattern = "[unclosed".into();
        let (responses, _) = converse(&[Request::Search { plan, limit: 5 }]);
        assert!(matches!(responses[0], Response::Error(_)));
    }

    #[test]
    fn hostile_frames_are_rejected() {
        // Length prefix far beyond the limit.
        let mut huge = io::Cursor::new(u32::MAX.to_le_bytes().to_vec());
        assert!(read_frame::<Request>(&mut huge, MAX_REQUEST).is_err());

        // A small frame claiming to contain an enormous string must fail
        // cleanly instead of allocating.
        let mut body = 0u32.to_le_bytes().to_vec(); // Request::Search
        body.extend(0u32.to_le_bytes()); // QueryKind::Substring
        body.extend(u64::MAX.to_le_bytes()); // pattern length
        let mut frame = (body.len() as u32).to_le_bytes().to_vec();
        frame.extend(body);
        assert!(read_frame::<Request>(&mut io::Cursor::new(frame), MAX_REQUEST).is_err());

        // Truncated frame.
        let mut cut = io::Cursor::new(vec![10, 0, 0, 0, 1, 2]);
        assert!(read_frame::<Request>(&mut cut, MAX_REQUEST).is_err());

        // Garbage payload.
        let mut junk = io::Cursor::new(vec![3, 0, 0, 0, 0xFF, 0xFF, 0xFF]);
        assert!(read_frame::<Request>(&mut junk, MAX_REQUEST).is_err());

        // Clean end of stream.
        assert!(read_frame::<Request>(&mut io::Cursor::new(vec![]), MAX_REQUEST).unwrap().is_none());
    }
}
