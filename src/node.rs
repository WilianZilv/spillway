//! Node: owns destination directories on one host. Runs health probes
//! ("doctor"), and executes stat/list/read/put/delete against them.
//!
//! Every filesystem call runs on the blocking pool behind a per-destination
//! semaphore and a timeout, so a hung NFS mount can only ever tie up its own
//! slots: callers get `Busy`/`Timeout` quickly instead of hanging.
//!
//! The same service backs the node embedded in the master (called in-process)
//! and the standalone `spillway node` process (called over HTTP, see `router`).

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, put};
use axum::{Json, Router};
use bytes::Bytes;
use futures::StreamExt;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use crate::proto::{now_ms, valid_rel, DestAssign, Entry, Kind, NodeError, ProbeReport, META_DIR};

const STAT_TIMEOUT: Duration = Duration::from_secs(1);
const LIST_TIMEOUT: Duration = Duration::from_secs(8);
const META_OP_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_EVERY: Duration = Duration::from_secs(2);
/// A probe still running after this long marks the destination as hung.
const HUNG_AFTER: Duration = Duration::from_secs(20);
const META_SLOTS: usize = 16;

/// Transfer counters (for the node panel). Per destination they restart when
/// it is reassigned; the service-wide ones only grow.
#[derive(Default)]
pub struct IoCounters {
    put_files: AtomicU64,
    put_bytes: AtomicU64,
    read_bytes: AtomicU64,
    failures: AtomicU64,
    inflight: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct IoView {
    pub put_files: u64,
    pub put_bytes: u64,
    pub read_bytes: u64,
    pub failures: u64,
    pub inflight: u64,
}

impl IoCounters {
    pub fn view(&self) -> IoView {
        IoView {
            put_files: self.put_files.load(Ordering::Relaxed),
            put_bytes: self.put_bytes.load(Ordering::Relaxed),
            read_bytes: self.read_bytes.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
            inflight: self.inflight.load(Ordering::Relaxed),
        }
    }
}

/// Counts a transfer in flight on the destination and the service.
struct Inflight<'a>(&'a IoCounters, Option<&'a IoCounters>);

impl<'a> Inflight<'a> {
    fn new(svc: &'a IoCounters, dest: Option<&'a IoCounters>) -> Self {
        svc.inflight.fetch_add(1, Ordering::Relaxed);
        if let Some(d) = dest {
            d.inflight.fetch_add(1, Ordering::Relaxed);
        }
        Inflight(svc, dest)
    }

    fn done(&self, r: &Result<u64, NodeError>) {
        for c in std::iter::once(self.0).chain(self.1) {
            match r {
                Ok(n) => {
                    c.put_files.fetch_add(1, Ordering::Relaxed);
                    c.put_bytes.fetch_add(*n, Ordering::Relaxed);
                }
                Err(_) => {
                    c.failures.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

impl Drop for Inflight<'_> {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::Relaxed);
        if let Some(d) = self.1 {
            d.inflight.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// A destination as the node panel shows it.
#[derive(Debug, Clone, Serialize)]
pub struct DestPanelView {
    pub id: String,
    pub path: String,
    pub expect_mount: bool,
    pub report: Option<ProbeReport>,
    pub io: IoView,
}

pub struct LocalDest {
    pub assign: DestAssign,
    io: IoCounters,
    meta_sem: Arc<Semaphore>,
    report: Mutex<Option<ProbeReport>>,
    probing: AtomicBool,
    probe_started: Mutex<Option<Instant>>,
    /// Leftover partial transfers are removed by the first probe (which is hang-protected).
    cleaned: AtomicBool,
    /// st_dev of the destination root seen by the last good probe (expect_mount only).
    mount_dev: std::sync::atomic::AtomicU64,
}

impl LocalDest {
    fn root(&self) -> &Path {
        Path::new(&self.assign.path)
    }

    /// For expect_mount destinations: the device the root must still be on.
    fn guard(&self) -> Result<Option<u64>, NodeError> {
        if !self.assign.expect_mount {
            return Ok(None);
        }
        match self.mount_dev.load(Ordering::Relaxed) {
            0 => Err(NodeError::Io("destino ainda não verificado como ponto de montagem".into())),
            dev => Ok(Some(dev)),
        }
    }
}

/// Re-checked right before anything is created under the root: between two
/// probes an NFS/loop mount can vanish, and writing then would silently fill
/// the parent (root) filesystem.
fn mount_ok(root: &Path, guard: Option<u64>) -> Result<(), NodeError> {
    let Some(dev) = guard else { return Ok(()) };
    let m = fs::metadata(root).map_err(io_err)?;
    if m.dev() != dev {
        return Err(NodeError::Io("o destino deixou de ser o ponto de montagem esperado (recusando gravar)".into()));
    }
    Ok(())
}

pub struct NodeService {
    pub id: String,
    /// Names this service's partial transfers and probe file inside a
    /// destination, so services of different masters can share a directory.
    tmp_tag: Arc<str>,
    io: IoCounters,
    dests: RwLock<HashMap<String, Arc<LocalDest>>>,
    pub fsync: AtomicBool,
}

/// Metadata attributes applied to a file written into a destination.
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct PutAttrs {
    pub mtime_ms: i64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

impl NodeService {
    pub fn new(id: String) -> Arc<Self> {
        let tag = id.clone();
        Self::with_tag(id, tag)
    }

    /// `tag` must be unique among everything that writes into the same
    /// destination directories (one per node id and master).
    pub fn with_tag(id: String, tag: String) -> Arc<Self> {
        Arc::new(NodeService { id, tmp_tag: tag.into(), io: IoCounters::default(), dests: RwLock::new(HashMap::new()), fsync: AtomicBool::new(false) })
    }

    /// Reconciles the set of destinations this node serves.
    pub fn set_dests(self: &Arc<Self>, wanted: Vec<DestAssign>) {
        let mut map = self.dests.write();
        let old = std::mem::take(&mut *map);
        for w in wanted {
            let prev = old.get(&w.id);
            if let Some(d) = prev.filter(|d| d.assign == w) {
                map.insert(w.id.clone(), d.clone());
                continue;
            }
            // A new generation of the same directory (re-enabled) is probed
            // afresh, but its tmp dir was already swept: sweeping it again
            // could delete a PUT still finishing under the old generation.
            let swept = prev.is_some_and(|d| d.assign.path == w.path && d.cleaned.load(Ordering::Relaxed));
            tracing::info!(node = %self.id, dest = %w.id, path = %w.path, "serving destination");
            let d = Arc::new(LocalDest {
                assign: w.clone(),
                meta_sem: Arc::new(Semaphore::new(META_SLOTS)),
                report: Mutex::new(None),
                probing: AtomicBool::new(false),
                probe_started: Mutex::new(None),
                cleaned: AtomicBool::new(swept),
                io: IoCounters::default(),
                mount_dev: std::sync::atomic::AtomicU64::new(0),
            });
            map.insert(w.id.clone(), d);
        }
    }

    pub fn io(&self) -> IoView {
        self.io.view()
    }

    /// Destinations with their latest probe and transfer counters, sorted by id.
    pub fn panel_dests(&self) -> Vec<DestPanelView> {
        let reports = self.reports();
        let mut out: Vec<DestPanelView> = self
            .dests
            .read()
            .values()
            .map(|d| DestPanelView {
                id: d.assign.id.clone(),
                path: d.assign.path.clone(),
                expect_mount: d.assign.expect_mount,
                report: reports.iter().find(|r| r.dest_id == d.assign.id).cloned(),
                io: d.io.view(),
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub fn assigned(&self) -> Vec<DestAssign> {
        self.dests.read().values().map(|d| d.assign.clone()).collect()
    }

    pub fn reports(&self) -> Vec<ProbeReport> {
        let map = self.dests.read();
        let mut out = Vec::with_capacity(map.len());
        for d in map.values() {
            let mut r = d.report.lock().clone();
            // A probe that has been running far longer than its timeout means the mount is hung.
            if let Some(started) = *d.probe_started.lock() {
                if d.probing.load(Ordering::Relaxed) && started.elapsed() > HUNG_AFTER {
                    r = Some(ProbeReport {
                        dest_id: d.assign.id.clone(),
                        ok: false,
                        error: Some(format!("teste travado há {:.0} s (montagem pendurada?)", started.elapsed().as_secs_f64())),
                        free_bytes: r.as_ref().map_or(0, |r| r.free_bytes),
                        total_bytes: r.as_ref().map_or(0, |r| r.total_bytes),
                        is_mount: r.as_ref().and_then(|r| r.is_mount),
                        probe_ms: started.elapsed().as_secs_f64() * 1000.0,
                        at_ms: now_ms(),
                        hung: true,
                        gen: d.assign.gen,
                    });
                }
            }
            if let Some(r) = r {
                out.push(r);
            }
        }
        out
    }

    pub fn report(&self, dest: &str) -> Option<ProbeReport> {
        // reuse the hung-probe logic of reports()
        if !self.dests.read().contains_key(dest) {
            return None;
        }
        self.reports().into_iter().find(|r| r.dest_id == dest)
    }

    fn dest(&self, id: &str) -> Result<Arc<LocalDest>, NodeError> {
        self.dests.read().get(id).cloned().ok_or(NodeError::UnknownDest)
    }

    /// Runs `f` on the blocking pool, bounded by the destination's semaphore and a timeout.
    async fn guarded<T, F>(d: &LocalDest, timeout: Duration, f: F) -> Result<T, NodeError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, NodeError> + Send + 'static,
    {
        let permit = match tokio::time::timeout(timeout, d.meta_sem.clone().acquire_owned()).await {
            Ok(Ok(p)) => p,
            _ => return Err(NodeError::Busy),
        };
        let h = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        });
        match tokio::time::timeout(timeout, h).await {
            Err(_) => Err(NodeError::Timeout),
            Ok(Err(e)) => Err(NodeError::Io(format!("task failed: {e}"))),
            Ok(Ok(r)) => r,
        }
    }

    pub async fn stat(&self, dest: &str, rel: &str) -> Result<Option<Entry>, NodeError> {
        if !valid_rel(rel) {
            return Err(NodeError::BadPath);
        }
        let d = self.dest(dest)?;
        let p = d.root().join(rel);
        let name = rel.rsplit('/').next().unwrap_or("").to_string();
        Self::guarded(&d, STAT_TIMEOUT, move || match fs::metadata(&p) {
            Ok(m) => Ok(entry_from_meta(name, &m)),
            Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENOTDIR) => Ok(None),
            Err(e) => Err(io_err(e)),
        })
        .await
    }

    /// Lists a directory. `Ok(None)` when it does not exist on this destination.
    pub async fn list(&self, dest: &str, rel: &str) -> Result<Option<Vec<Entry>>, NodeError> {
        if !valid_rel(rel) {
            return Err(NodeError::BadPath);
        }
        let d = self.dest(dest)?;
        let p = d.root().join(rel);
        let at_root = rel.is_empty();
        Self::guarded(&d, LIST_TIMEOUT, move || {
            let rd = match fs::read_dir(&p) {
                Ok(rd) => rd,
                Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ENOTDIR) => return Ok(None),
                Err(e) => return Err(io_err(e)),
            };
            let mut out = Vec::new();
            for ent in rd {
                let ent = ent.map_err(io_err)?;
                let Ok(name) = ent.file_name().into_string() else { continue };
                if at_root && name == META_DIR {
                    continue;
                }
                if let Ok(m) = ent.metadata() {
                    if let Some(e) = entry_from_meta(name, &m) {
                        out.push(e);
                    }
                }
            }
            Ok(Some(out))
        })
        .await
        // A listing stats every entry, so a big directory on a busy disk can
        // outlast the timeout while the destination is fine. Reported as a
        // plain I/O error, the master fails this readdir only instead of
        // taking the destination out of every lookup.
        .map_err(|e| match e {
            NodeError::Timeout | NodeError::Busy => NodeError::Io(format!("listagem lenta (mais de {} s)", LIST_TIMEOUT.as_secs())),
            e => e,
        })
    }

    pub async fn read(&self, dest: &str, rel: &str, offset: u64, len: u32) -> Result<Bytes, NodeError> {
        let r = self.read_inner(dest, rel, offset, len).await;
        if let Ok(b) = &r {
            self.io.read_bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
            if let Ok(d) = self.dest(dest) {
                d.io.read_bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
            }
        }
        r
    }

    async fn read_inner(&self, dest: &str, rel: &str, offset: u64, len: u32) -> Result<Bytes, NodeError> {
        if !valid_rel(rel) || rel.is_empty() {
            return Err(NodeError::BadPath);
        }
        let d = self.dest(dest)?;
        let p = d.root().join(rel);
        let len = len.min(8 * 1024 * 1024) as usize;
        Self::guarded(&d, META_OP_TIMEOUT * 2, move || {
            let mut f = File::open(&p).map_err(io_err)?;
            f.seek(SeekFrom::Start(offset)).map_err(io_err)?;
            let mut buf = vec![0u8; len];
            let mut got = 0;
            while got < len {
                match f.read(&mut buf[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(io_err(e)),
                }
            }
            buf.truncate(got);
            Ok(Bytes::from(buf))
        })
        .await
    }

    pub async fn delete(&self, dest: &str, rel: &str) -> Result<(), NodeError> {
        if !valid_rel(rel) || rel.is_empty() {
            return Err(NodeError::BadPath);
        }
        let d = self.dest(dest)?;
        let p = d.root().join(rel);
        Self::guarded(&d, META_OP_TIMEOUT, move || match fs::remove_file(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(NodeError::NotFound),
            Err(e) => Err(io_err(e)),
        })
        .await
    }

    /// Removes an empty directory from the destination (`rmdir` through the
    /// mount). A directory that still has entries is left alone.
    pub async fn delete_dir(&self, dest: &str, rel: &str) -> Result<(), NodeError> {
        if !valid_rel(rel) || rel.is_empty() {
            return Err(NodeError::BadPath);
        }
        let d = self.dest(dest)?;
        let p = d.root().join(rel);
        Self::guarded(&d, META_OP_TIMEOUT, move || match fs::remove_dir(&p) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(NodeError::NotFound),
            Err(e) => Err(io_err(e)),
        })
        .await
    }

    /// Copies a local file (the RAM spool) into the destination: temp file in
    /// META_DIR, copy (copy_file_range under the hood), attrs, optional fsync,
    /// then an atomic rename so readers never observe a partial file.
    pub async fn put_from_path(&self, dest: &str, rel: &str, src: PathBuf, attrs: PutAttrs, timeout: Duration) -> Result<u64, NodeError> {
        let d = self.dest(dest).ok();
        let g = Inflight::new(&self.io, d.as_deref().map(|d| &d.io));
        let r = self.put_from_path_inner(dest, rel, src, attrs, timeout).await;
        g.done(&r);
        r
    }

    async fn put_from_path_inner(
        &self,
        dest: &str,
        rel: &str,
        src: PathBuf,
        attrs: PutAttrs,
        timeout: Duration,
    ) -> Result<u64, NodeError> {
        if !valid_rel(rel) || rel.is_empty() {
            return Err(NodeError::BadPath);
        }
        let d = self.dest(dest)?;
        let guard = d.guard()?;
        let root = d.root().to_path_buf();
        let rel = rel.to_string();
        let fsync = self.fsync.load(Ordering::Relaxed);
        let tag = self.tmp_tag.clone();
        let h = tokio::task::spawn_blocking(move || -> Result<u64, NodeError> {
            let (tmp, mut out) = open_tmp(&root, &tag, guard)?;
            let res = (|| {
                let mut input = File::open(&src).map_err(io_err)?;
                let n = io::copy(&mut input, &mut out).map_err(io_err)?;
                finish_put(&root, &rel, &tmp, out, attrs, fsync, guard)?;
                Ok(n)
            })();
            if res.is_err() {
                let _ = fs::remove_file(&tmp);
            }
            res
        });
        match tokio::time::timeout(timeout, h).await {
            Err(_) => Err(NodeError::Timeout),
            Ok(Err(e)) => Err(NodeError::Io(format!("task failed: {e}"))),
            Ok(Ok(r)) => r,
        }
    }

    /// Same as `put_from_path` but the bytes arrive as a stream (remote master).
    pub async fn put_stream<S, E>(&self, dest: &str, rel: &str, body: S, attrs: PutAttrs, expect: Option<u64>) -> Result<u64, NodeError>
    where
        S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        let d = self.dest(dest).ok();
        let g = Inflight::new(&self.io, d.as_deref().map(|d| &d.io));
        let r = self.put_stream_inner(dest, rel, body, attrs, expect).await;
        g.done(&r);
        r
    }

    async fn put_stream_inner<S, E>(&self, dest: &str, rel: &str, mut body: S, attrs: PutAttrs, expect: Option<u64>) -> Result<u64, NodeError>
    where
        S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
        E: std::fmt::Display,
    {
        if !valid_rel(rel) || rel.is_empty() {
            return Err(NodeError::BadPath);
        }
        let d = self.dest(dest)?;
        let guard = d.guard()?;
        let root = d.root().to_path_buf();
        let r2 = root.clone();
        let tag = self.tmp_tag.clone();
        let (tmp, std_file) = tokio::task::spawn_blocking(move || open_tmp(&r2, &tag, guard))
            .await
            .map_err(|e| NodeError::Io(e.to_string()))??;
        let mut out = tokio::fs::File::from_std(std_file);
        let mut n = 0u64;
        let res: Result<(), NodeError> = async {
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(|e| NodeError::Io(format!("body: {e}")))?;
                out.write_all(&chunk).await.map_err(io_err)?;
                n += chunk.len() as u64;
            }
            out.flush().await.map_err(io_err)?;
            if let Some(exp) = expect {
                if exp != n {
                    return Err(NodeError::Io(format!("short body: got {n} of {exp} bytes")));
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = res {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
        let out = out.into_std().await;
        let fsync = self.fsync.load(Ordering::Relaxed);
        let rel = rel.to_string();
        let tmp2 = tmp.clone();
        let r = tokio::task::spawn_blocking(move || finish_put(&root, &rel, &tmp2, out, attrs, fsync, guard))
            .await
            .map_err(|e| NodeError::Io(e.to_string()))?;
        if r.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        r.map(|_| n)
    }

    /// Probe loop: every destination is checked every PROBE_EVERY; a probe that
    /// is still stuck is not restarted (reports() flags it as hung instead).
    pub async fn probe_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(PROBE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.probe_all_now().await;
        }
    }

    /// Starts a probe on every idle destination and waits (bounded) for them.
    pub async fn probe_all_now(&self) {
        let dests: Vec<Arc<LocalDest>> = self.dests.read().values().cloned().collect();
        let mut handles = Vec::new();
        for d in dests {
            if d.probing.swap(true, Ordering::AcqRel) {
                continue;
            }
            *d.probe_started.lock() = Some(Instant::now());
            let d2 = d.clone();
            let tag = self.tmp_tag.clone();
            let h = tokio::task::spawn_blocking(move || {
                let t0 = Instant::now();
                if !d2.cleaned.swap(true, Ordering::AcqRel) {
                    sweep_tmp(&d2.root().join(META_DIR).join("tmp"), &tag);
                }
                let r = probe(&d2.assign, &tag);
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let report = match r {
                    Ok((free, total, is_mount, dev)) => {
                        d2.mount_dev.store(if is_mount { dev } else { 0 }, Ordering::Relaxed);
                        ProbeReport {
                            dest_id: d2.assign.id.clone(),
                            ok: true,
                            error: None,
                            free_bytes: free,
                            total_bytes: total,
                            is_mount: Some(is_mount),
                            probe_ms: ms,
                            at_ms: now_ms(),
                            hung: false,
                            gen: d2.assign.gen,
                        }
                    }
                    Err((e, free, total, is_mount)) => ProbeReport {
                        dest_id: d2.assign.id.clone(),
                        ok: false,
                        error: Some(e),
                        free_bytes: free,
                        total_bytes: total,
                        is_mount,
                        probe_ms: ms,
                        at_ms: now_ms(),
                        hung: false,
                        gen: d2.assign.gen,
                    },
                };
                *d2.report.lock() = Some(report);
                d2.probing.store(false, Ordering::Release);
            });
            handles.push(h);
        }
        // all destinations in parallel, one bounded wait
        let _ = tokio::time::timeout(PROBE_TIMEOUT, futures::future::join_all(handles)).await;
    }
}

type ProbeErr = (String, u64, u64, Option<bool>);

/// Doctor: directory exists, statvfs sane, mountpoint (if required), needle write+fsync+readback.
/// Partial transfers older than this belong to nobody: no PUT lasts that long.
const STALE_PART: Duration = Duration::from_secs(6 * 3600);

/// Removes this service's leftover partial transfers. Other services' tmp
/// dirs (another master sharing the directory) may hold transfers in flight:
/// only their stale parts go, as do loose parts of the old flat layout.
fn sweep_tmp(tmp: &Path, tag: &str) {
    let _ = fs::remove_dir_all(tmp.join(tag));
    let stale = |p: &Path| {
        p.extension().is_some_and(|e| e == "part")
            && fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > STALE_PART))
    };
    let Ok(entries) = fs::read_dir(tmp) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            if let Ok(inner) = fs::read_dir(&p) {
                for f in inner.flatten() {
                    if stale(&f.path()) {
                        let _ = fs::remove_file(f.path());
                    }
                }
            }
            let _ = fs::remove_dir(&p); // only if empty
        } else if stale(&p) {
            let _ = fs::remove_file(&p);
        }
    }
}

fn probe(a: &DestAssign, tag: &str) -> Result<(u64, u64, bool, u64), ProbeErr> {
    let root = Path::new(&a.path);
    let meta = fs::metadata(root).map_err(|e| (format!("stat: {e}"), 0, 0, None))?;
    if !meta.is_dir() {
        return Err(("não é um diretório".into(), 0, 0, None));
    }
    let (free, total) = statvfs(root).map_err(|e| (format!("statvfs: {e}"), 0, 0, None))?;
    if total == 0 {
        return Err(("statvfs informa zero blocos".into(), 0, 0, None));
    }
    let is_mount = match root.parent() {
        None => true,
        Some(parent) => fs::metadata(parent).map(|pm| pm.dev() != meta.dev()).unwrap_or(false),
    };
    if a.expect_mount && !is_mount {
        return Err(("não é um ponto de montagem (recusando gravar no disco de cima)".into(), free, total, Some(false)));
    }
    let err = |e: String| (e, free, total, Some(is_mount));
    let dir = root.join(META_DIR);
    fs::create_dir_all(&dir).map_err(|e| err(format!("mkdir {META_DIR}: {e}")))?;
    let needle = dir.join(format!("needle-{tag}"));
    let content = format!("spillway probe {}", now_ms());
    {
        let mut f = File::create(&needle).map_err(|e| err(format!("teste de escrita: {e}")))?;
        f.write_all(content.as_bytes()).map_err(|e| err(format!("teste de escrita: {e}")))?;
    }
    let back = fs::read(&needle).map_err(|e| err(format!("leitura do teste: {e}")))?;
    if back != content.as_bytes() {
        return Err(err("conteúdo do teste não confere na releitura".into()));
    }
    Ok((free, total, is_mount, meta.dev()))
}

pub fn statvfs(p: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let frsize = if st.f_frsize > 0 { st.f_frsize } else { st.f_bsize } as u64;
    Ok((st.f_bavail as u64 * frsize, st.f_blocks as u64 * frsize))
}

fn open_tmp(root: &Path, tag: &str, guard: Option<u64>) -> Result<(PathBuf, File), NodeError> {
    mount_ok(root, guard)?;
    let dir = root.join(META_DIR).join("tmp").join(tag);
    fs::create_dir_all(&dir).map_err(io_err)?;
    let name = format!("{:016x}.part", rand::random::<u64>());
    let tmp = dir.join(name);
    let f = File::create(&tmp).map_err(io_err)?;
    Ok((tmp, f))
}

fn finish_put(root: &Path, rel: &str, tmp: &Path, out: File, a: PutAttrs, fsync: bool, guard: Option<u64>) -> Result<(), NodeError> {
    if fsync {
        out.sync_all().map_err(io_err)?;
    }
    let mtime = UNIX_EPOCH + Duration::from_millis(a.mtime_ms.max(0) as u64);
    let _ = out.set_modified(mtime);
    let _ = out.set_permissions(fs::Permissions::from_mode(a.mode & 0o7777));
    let _ = std::os::unix::fs::fchown(&out, Some(a.uid), Some(a.gid));
    drop(out);
    let fin = root.join(rel);
    mount_ok(root, guard)?;
    if let Some(parent) = fin.parent() {
        fs::create_dir_all(parent).map_err(io_err)?;
    }
    fs::rename(tmp, &fin).map_err(io_err)?;
    Ok(())
}

fn entry_from_meta(name: String, m: &fs::Metadata) -> Option<Entry> {
    let kind = if m.is_dir() {
        Kind::Dir
    } else if m.is_file() {
        Kind::File
    } else {
        return None;
    };
    let mtime_ms = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as i64);
    Some(Entry { name, kind, size: if kind == Kind::File { m.len() } else { 0 }, mtime_ms, mode: m.mode(), uid: m.uid(), gid: m.gid() })
}

fn io_err(e: io::Error) -> NodeError {
    if e.kind() == io::ErrorKind::NotFound {
        NodeError::NotFound
    } else {
        NodeError::Io(e.to_string())
    }
}

// ---------------------------------------------------------------------------
// HTTP data API (standalone node)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct NodeHttp {
    svc: Arc<NodeService>,
    token: Arc<String>,
}

#[derive(Deserialize)]
struct PathQ {
    path: String,
}

#[derive(Deserialize)]
struct ReadQ {
    path: String,
    offset: u64,
    len: u32,
}

#[derive(Deserialize)]
struct PutQ {
    path: String,
    mtime_ms: i64,
    mode: u32,
    uid: u32,
    gid: u32,
    size: Option<u64>,
}

fn node_err(e: NodeError) -> Response {
    let status = match e {
        NodeError::UnknownDest => StatusCode::CONFLICT,
        NodeError::NotFound => StatusCode::NOT_FOUND,
        NodeError::BadPath => StatusCode::BAD_REQUEST,
        NodeError::Timeout => StatusCode::GATEWAY_TIMEOUT,
        NodeError::Busy => StatusCode::SERVICE_UNAVAILABLE,
        NodeError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, Json(serde_json::json!({ "error": e.code(), "message": e.to_string() }))).into_response()
}

fn authorized(h: &HeaderMap, token: &str) -> bool {
    h.get("authorization").and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")).is_some_and(|t| t == token)
}

macro_rules! auth {
    ($st:expr, $h:expr) => {
        if !authorized(&$h, &$st.token) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    };
}

async fn h_stat(State(st): State<NodeHttp>, h: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<PathQ>) -> Response {
    auth!(st, h);
    match st.svc.stat(&id, &q.path).await {
        Ok(e) => Json(e).into_response(),
        Err(e) => node_err(e),
    }
}

async fn h_list(State(st): State<NodeHttp>, h: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<PathQ>) -> Response {
    auth!(st, h);
    match st.svc.list(&id, &q.path).await {
        Ok(e) => Json(e).into_response(),
        Err(e) => node_err(e),
    }
}

async fn h_read(State(st): State<NodeHttp>, h: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<ReadQ>) -> Response {
    auth!(st, h);
    match st.svc.read(&id, &q.path, q.offset, q.len).await {
        Ok(b) => b.into_response(),
        Err(e) => node_err(e),
    }
}

async fn h_put(State(st): State<NodeHttp>, h: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<PutQ>, body: Body) -> Response {
    auth!(st, h);
    let attrs = PutAttrs { mtime_ms: q.mtime_ms, mode: q.mode, uid: q.uid, gid: q.gid };
    let mut body = body.into_data_stream();
    match st.svc.put_stream(&id, &q.path, &mut body, attrs, q.size).await {
        Ok(n) => Json(serde_json::json!({ "size": n })).into_response(),
        Err(e) => {
            // Refused before the upload was read (unknown destination, bad
            // path, mount missing): read the rest so the client gets this
            // answer instead of a connection reset that looks like a network
            // failure. Bounded, in case the client stalls.
            let _ = tokio::time::timeout(Duration::from_secs(30), async { while body.next().await.is_some() {} }).await;
            node_err(e)
        }
    }
}

async fn h_delete(State(st): State<NodeHttp>, h: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<PathQ>) -> Response {
    auth!(st, h);
    match st.svc.delete(&id, &q.path).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => node_err(e),
    }
}

async fn h_delete_dir(State(st): State<NodeHttp>, h: HeaderMap, UrlPath(id): UrlPath<String>, Query(q): Query<PathQ>) -> Response {
    auth!(st, h);
    match st.svc.delete_dir(&id, &q.path).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => node_err(e),
    }
}

async fn h_health(State(st): State<NodeHttp>) -> Response {
    Json(serde_json::json!({ "node": st.svc.id, "version": crate::proto::VERSION, "dests": st.svc.assigned() })).into_response()
}

pub fn router(svc: Arc<NodeService>, token: String) -> Router {
    Router::new()
        .route("/v1/health", get(h_health))
        .route("/v1/dest/{id}/stat", get(h_stat))
        .route("/v1/dest/{id}/list", get(h_list))
        .route("/v1/dest/{id}/read", get(h_read))
        .route("/v1/dest/{id}/file", put(h_put).delete(h_delete))
        .route("/v1/dest/{id}/dir", delete(h_delete_dir))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(NodeHttp { svc, token: Arc::new(token) })
}

// ---------------------------------------------------------------------------
// Standalone node process
// ---------------------------------------------------------------------------

pub struct NodeArgs {
    pub id: String,
    /// One or more masters. Each gets its own destinations, token and temp
    /// files; the first is served at the root URL, the k-th under /m/k.
    pub masters: Vec<String>,
    /// One token for all masters, or one per master (same order).
    pub tokens: Vec<String>,
    pub listen: String,
    pub advertise: String,
}

/// Short stable id of a master URL: names that master's temp files.
fn url_tag(url: &str) -> String {
    let mut h: u32 = 0x811c9dc5;
    for b in url.trim_end_matches('/').bytes() {
        h = (h ^ b as u32).wrapping_mul(0x0100_0193);
    }
    format!("{h:08x}")
}

/// URL prefix under which the k-th master reaches this node.
fn master_prefix(k: usize) -> String {
    if k == 0 {
        String::new()
    } else {
        format!("/m/{k}")
    }
}

pub async fn run(args: NodeArgs) -> anyhow::Result<()> {
    anyhow::ensure!(!args.masters.is_empty(), "at least one --master is required");
    anyhow::ensure!(
        args.tokens.len() == 1 || args.tokens.len() == args.masters.len(),
        "give one --token for all masters or one per master ({} masters, {} tokens)",
        args.masters.len(),
        args.tokens.len()
    );
    let mut seen = std::collections::HashSet::new();
    for m in &args.masters {
        anyhow::ensure!(seen.insert(m.trim_end_matches('/')), "master {m} listed twice");
    }

    let mut app = Router::new();
    let mut links = Vec::new();
    for (k, master) in args.masters.iter().enumerate() {
        let token = args.tokens.get(k).unwrap_or(&args.tokens[0]).clone();
        let svc = NodeService::with_tag(args.id.clone(), format!("{}-{}", args.id, url_tag(master)));
        tokio::spawn(svc.clone().probe_loop());
        let r = router(svc.clone(), token.clone());
        app = if k == 0 { app.merge(r) } else { app.nest(&master_prefix(k), r) };
        let link = Arc::new(LinkState {
            url: master.trim_end_matches('/').to_string(),
            token,
            advertise: format!("{}{}", args.advertise.trim_end_matches('/'), master_prefix(k)),
            connected_since_ms: AtomicI64::new(0),
            last_ok_ms: AtomicI64::new(0),
            failures: AtomicU32::new(0),
            last_error: Mutex::new(None),
        });
        links.push((svc, link));
    }
    let started_at_ms = now_ms();
    let panel = Arc::new(NodePanel {
        id: args.id.clone(),
        hostname: hostname(),
        started_at_ms,
        listen: args.listen.clone(),
        links: links.clone(),
        samples: Mutex::new(VecDeque::new()),
    });
    tokio::spawn(panel.clone().sample_loop());
    let app = app
        .route("/api/role", get(|| async { Json(serde_json::json!({ "role": "node" })) }))
        .merge(Router::new().route("/api/node", get(h_panel)).with_state(panel))
        .fallback(crate::web::h_static);

    let listener = tokio::net::TcpListener::bind(&args.listen).await?;
    tracing::info!(node = %args.id, listen = %args.listen, masters = %args.masters.join(", "), "node started");
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!(error = %e, "node http server stopped");
        }
    });

    let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build()?;
    for (svc, link) in links {
        tokio::spawn(heartbeat_loop(svc, link, client.clone(), args.id.clone(), started_at_ms));
    }
    tokio::signal::ctrl_c().await?;
    tracing::info!("node shutting down");
    Ok(())
}

/// One master as this node sees it (node panel).
pub struct LinkState {
    url: String,
    token: String,
    advertise: String,
    /// 0 while disconnected.
    connected_since_ms: AtomicI64,
    last_ok_ms: AtomicI64,
    failures: AtomicU32,
    last_error: Mutex<Option<String>>,
}

impl LinkState {
    fn ok(&self) {
        let now = now_ms();
        self.last_ok_ms.store(now, Ordering::Relaxed);
        let _ = self.connected_since_ms.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed);
        self.failures.store(0, Ordering::Relaxed);
        *self.last_error.lock() = None;
    }

    fn fail(&self, e: String) -> u32 {
        self.connected_since_ms.store(0, Ordering::Relaxed);
        *self.last_error.lock() = Some(e);
        self.failures.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// Totals every SAMPLE_EVERY, kept for the panel's charts.
const SAMPLE_EVERY: Duration = Duration::from_secs(2);
const SAMPLES_KEPT: usize = 450; // 15 min

#[derive(Debug, Clone, Copy, Serialize)]
struct Sample {
    t_ms: i64,
    put_bytes: u64,
    read_bytes: u64,
    put_files: u64,
    failures: u64,
}

struct NodePanel {
    id: String,
    hostname: String,
    started_at_ms: i64,
    listen: String,
    links: Vec<(Arc<NodeService>, Arc<LinkState>)>,
    samples: Mutex<VecDeque<Sample>>,
}

impl NodePanel {
    fn totals(&self) -> IoView {
        let mut t = IoView::default();
        for (svc, _) in &self.links {
            let v = svc.io();
            t.put_files += v.put_files;
            t.put_bytes += v.put_bytes;
            t.read_bytes += v.read_bytes;
            t.failures += v.failures;
            t.inflight += v.inflight;
        }
        t
    }

    async fn sample_loop(self: Arc<Self>) {
        let mut tick = tokio::time::interval(SAMPLE_EVERY);
        loop {
            tick.tick().await;
            let t = self.totals();
            let mut q = self.samples.lock();
            q.push_back(Sample { t_ms: now_ms(), put_bytes: t.put_bytes, read_bytes: t.read_bytes, put_files: t.put_files, failures: t.failures });
            while q.len() > SAMPLES_KEPT {
                q.pop_front();
            }
        }
    }

    fn view(&self) -> serde_json::Value {
        let now = now_ms();
        let masters: Vec<_> = self
            .links
            .iter()
            .map(|(svc, l)| {
                let last_ok = l.last_ok_ms.load(Ordering::Relaxed);
                serde_json::json!({
                    "url": l.url,
                    "advertise": l.advertise,
                    "connected": last_ok > 0 && now - last_ok < 10_000,
                    "connected_since_ms": l.connected_since_ms.load(Ordering::Relaxed),
                    "last_ok_ms": last_ok,
                    "failures": l.failures.load(Ordering::Relaxed),
                    "last_error": l.last_error.lock().clone(),
                    "io": svc.io(),
                    "dests": svc.panel_dests(),
                })
            })
            .collect();
        serde_json::json!({
            "node": { "id": self.id, "hostname": self.hostname, "version": crate::proto::VERSION, "started_at_ms": self.started_at_ms, "listen": self.listen },
            "now_ms": now,
            "totals": self.totals(),
            "masters": masters,
            "samples": self.samples.lock().iter().copied().collect::<Vec<_>>(),
        })
    }

    /// Any master's cluster token opens the panel (header or ?token=).
    fn authorized(&self, h: &HeaderMap, query: Option<&str>) -> bool {
        self.links.iter().any(|(_, l)| {
            authorized(h, &l.token) || query.is_some_and(|q| q.split('&').any(|kv| kv.strip_prefix("token=").is_some_and(|t| t == l.token)))
        })
    }
}

async fn h_panel(State(p): State<Arc<NodePanel>>, h: HeaderMap, uri: axum::http::Uri) -> Response {
    if !p.authorized(&h, uri.query()) {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({ "error": "token required" }))).into_response();
    }
    Json(p.view()).into_response()
}

/// Keeps one master informed (reports) and applies the destinations it assigns.
async fn heartbeat_loop(svc: Arc<NodeService>, link: Arc<LinkState>, client: reqwest::Client, id: String, started_at_ms: i64) {
    let hostname = hostname();
    let (master, token, advertise) = (link.url.clone(), link.token.clone(), link.advertise.clone());
    let url = format!("{master}/cluster/heartbeat");
    let mut failures = 0u32;
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    loop {
        tick.tick().await;
        let hb = crate::proto::Heartbeat {
            node_id: id.clone(),
            url: advertise.clone(),
            hostname: hostname.clone(),
            version: crate::proto::VERSION.into(),
            started_at_ms,
            reports: svc.reports(),
            sent_at_ms: now_ms(),
        };
        let res = client.post(&url).bearer_auth(&token).json(&hb).send().await;
        match res {
            Ok(r) if r.status().is_success() => match r.json::<crate::proto::HeartbeatResp>().await {
                Ok(resp) => {
                    if failures > 0 {
                        tracing::info!(master = %master, "reconnected to master");
                    }
                    failures = 0;
                    link.ok();
                    let changed = {
                        let mut a = svc.assigned();
                        let mut b = resp.dests.clone();
                        a.sort_by(|x, y| x.id.cmp(&y.id));
                        b.sort_by(|x, y| x.id.cmp(&y.id));
                        a != b
                    };
                    svc.set_dests(resp.dests);
                    if changed {
                        svc.probe_all_now().await;
                    }
                }
                Err(e) => {
                    link.fail(format!("resposta inválida: {e}"));
                    tracing::warn!(master = %master, error = %e, "bad heartbeat response")
                }
            },
            Ok(r) => {
                failures += 1;
                link.fail(format!("master recusou o heartbeat (HTTP {}): confira o token", r.status().as_u16()));
                if failures == 1 || failures % 30 == 0 {
                    tracing::warn!(master = %master, status = %r.status(), "master rejected heartbeat (check --token)");
                }
            }
            Err(e) => {
                failures += 1;
                link.fail(format!("master inacessível: {e}"));
                if failures == 1 || failures % 30 == 0 {
                    tracing::warn!(master = %master, error = %e, "master unreachable");
                }
            }
        }
    }
}

pub fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_string()).unwrap_or_else(|_| "unknown".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assign(id: &str, p: &Path) -> DestAssign {
        DestAssign { id: id.into(), path: p.to_string_lossy().into(), expect_mount: false, gen: 1 }
    }

    #[test]
    fn sweep_keeps_other_masters_transfers() {
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join(META_DIR).join("tmp");
        let part = |p: PathBuf, age_h: u64| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let f = File::create(&p).unwrap();
            f.set_modified(std::time::SystemTime::now() - Duration::from_secs(age_h * 3600)).unwrap();
            p
        };
        let mine = part(tmp.join("a").join("1.part"), 0);
        let theirs = part(tmp.join("b").join("2.part"), 0);
        let theirs_old = part(tmp.join("b").join("3.part"), 7);
        let legacy_old = part(tmp.join("4.part"), 7);
        let legacy_new = part(tmp.join("5.part"), 0);
        let empty_other = tmp.join("c");
        fs::create_dir_all(&empty_other).unwrap();
        sweep_tmp(&tmp, "a");
        assert!(!mine.exists() && !mine.parent().unwrap().exists(), "own leftovers go");
        assert!(theirs.exists(), "another master's fresh transfer stays");
        assert!(!theirs_old.exists() && !legacy_old.exists(), "stale parts go");
        assert!(legacy_new.exists(), "a fresh loose part may still be in flight");
        assert!(!empty_other.exists(), "empty dirs of others go");
    }

    #[tokio::test]
    async fn two_masters_share_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let a = NodeService::with_tag("n".into(), format!("n-{}", url_tag("http://m1:7070")));
        let b = NodeService::with_tag("n".into(), format!("n-{}", url_tag("http://m2:7070/")));
        assert_ne!(a.tmp_tag, b.tmp_tag);
        a.set_dests(vec![assign("d", dir.path())]);
        a.probe_all_now().await;
        // a transfer of master A is in flight when master B first probes the same directory
        let (part, _f) = open_tmp(dir.path(), &a.tmp_tag, None).unwrap();
        b.set_dests(vec![assign("d", dir.path())]);
        b.probe_all_now().await;
        assert!(b.report("d").unwrap().ok);
        assert!(part.exists(), "B's first probe must not sweep A's transfer");
        // both write and see each other's files
        let src = dir.path().join("src.bin");
        fs::write(&src, b"abc").unwrap();
        let attrs = PutAttrs { mtime_ms: 1_000, mode: 0o644, uid: 0, gid: 0 };
        a.put_from_path("d", "x/1.mp4", src.clone(), attrs, Duration::from_secs(5)).await.unwrap();
        b.put_from_path("d", "x/2.mp4", src, attrs, Duration::from_secs(5)).await.unwrap();
        let names: Vec<String> = b.list("d", "x").await.unwrap().unwrap().into_iter().map(|e| e.name).collect();
        assert!(names.contains(&"1.mp4".to_string()) && names.contains(&"2.mp4".to_string()));
    }

    #[test]
    fn master_urls_and_prefixes() {
        assert_eq!(url_tag("http://m:7070"), url_tag("http://m:7070/"));
        assert_ne!(url_tag("http://m1:7070"), url_tag("http://m2:7070"));
        assert_eq!(master_prefix(0), "");
        assert_eq!(master_prefix(2), "/m/2");
    }

    #[tokio::test]
    async fn put_stat_list_read_delete() {
        let dir = tempfile::tempdir().unwrap();
        let svc = NodeService::new("n".into());
        svc.set_dests(vec![assign("d", dir.path())]);
        let src = dir.path().join("src.bin");
        fs::write(&src, b"hello spillway").unwrap();
        let attrs = PutAttrs { mtime_ms: 1_700_000_000_000, mode: 0o640, uid: 0, gid: 0 };
        let n = svc.put_from_path("d", "cam/2026-01-01/a.mp4", src, attrs, Duration::from_secs(5)).await.unwrap();
        assert_eq!(n, 14);
        let e = svc.stat("d", "cam/2026-01-01/a.mp4").await.unwrap().unwrap();
        assert_eq!((e.kind, e.size, e.mtime_ms, e.mode & 0o777), (Kind::File, 14, 1_700_000_000_000, 0o640));
        assert_eq!(svc.stat("d", "cam/nope").await.unwrap(), None);
        assert_eq!(svc.stat("d", "cam/2026-01-01/a.mp4/x").await.unwrap(), None);
        let root = svc.list("d", "").await.unwrap().unwrap();
        let names: Vec<_> = root.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"cam") && !names.contains(&META_DIR), "{names:?}");
        assert_eq!(svc.list("d", "missing").await.unwrap(), None);
        let b = svc.read("d", "cam/2026-01-01/a.mp4", 6, 100).await.unwrap();
        assert_eq!(&b[..], b"spillway");
        // no temp files left behind
        assert_eq!(fs::read_dir(dir.path().join(META_DIR).join("tmp").join("n")).unwrap().count(), 0);
        svc.delete("d", "cam/2026-01-01/a.mp4").await.unwrap();
        assert_eq!(svc.delete("d", "cam/2026-01-01/a.mp4").await, Err(NodeError::NotFound));
        assert_eq!(svc.stat("x", "a").await, Err(NodeError::UnknownDest));
        assert_eq!(svc.stat("d", "../etc").await, Err(NodeError::BadPath));
    }

    #[tokio::test]
    async fn refused_put_answers_instead_of_resetting() {
        let dir = tempfile::tempdir().unwrap();
        let svc = NodeService::new("n".into());
        svc.set_dests(vec![assign("d", dir.path())]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router(svc, "tok".into())).await });
        let body = vec![7u8; 16 << 20]; // far beyond the socket buffers
        let r = reqwest::Client::new()
            .put(format!("http://{addr}/v1/dest/gone/file?path=a.mp4&mtime_ms=0&mode=420&uid=0&gid=0&size={}", body.len()))
            .bearer_auth("tok")
            .body(body)
            .send()
            .await
            .expect("an answer, not a connection error");
        assert_eq!(r.status(), StatusCode::CONFLICT);
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v["error"], "unknown_dest");
    }

    #[tokio::test]
    async fn put_stream_rejects_short_body() {
        let dir = tempfile::tempdir().unwrap();
        let svc = NodeService::new("n".into());
        svc.set_dests(vec![assign("d", dir.path())]);
        let attrs = PutAttrs { mtime_ms: 0, mode: 0o644, uid: 0, gid: 0 };
        let chunks = vec![Ok::<_, String>(Bytes::from_static(b"abc"))];
        let r = svc.put_stream("d", "x.mp4", futures::stream::iter(chunks), attrs, Some(10)).await;
        assert!(matches!(r, Err(NodeError::Io(_))));
        assert!(!dir.path().join("x.mp4").exists());
        let chunks = vec![Ok::<_, String>(Bytes::from_static(b"abc")), Ok(Bytes::from_static(b"def"))];
        let n = svc.put_stream("d", "x.mp4", futures::stream::iter(chunks), attrs, Some(6)).await.unwrap();
        assert_eq!(n, 6);
        assert_eq!(fs::read(dir.path().join("x.mp4")).unwrap(), b"abcdef");
    }

    #[tokio::test]
    async fn probe_reports_health() {
        let dir = tempfile::tempdir().unwrap();
        let svc = NodeService::new("n".into());
        let missing = dir.path().join("missing");
        svc.set_dests(vec![assign("ok", dir.path()), assign("bad", &missing)]);
        svc.probe_all_now().await;
        let reps = svc.reports();
        let ok = reps.iter().find(|r| r.dest_id == "ok").unwrap();
        assert!(ok.ok && ok.total_bytes > 0, "{ok:?}");
        let bad = reps.iter().find(|r| r.dest_id == "bad").unwrap();
        assert!(!bad.ok && bad.error.as_deref().unwrap().starts_with("stat"));
    }

    #[tokio::test]
    async fn expect_mount_rejects_plain_dir() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("nfs");
        fs::create_dir(&sub).unwrap();
        let svc = NodeService::new("n".into());
        svc.set_dests(vec![DestAssign { id: "m".into(), path: sub.to_string_lossy().into(), expect_mount: true, gen: 1 }]);
        svc.probe_all_now().await;
        let r = &svc.reports()[0];
        assert!(!r.ok && r.error.as_deref().unwrap().contains("ponto de montagem"));
        assert_eq!(r.is_mount, Some(false));
    }
}
