//! FX audition: plays a range of a media file through one track's FX chain
//! with a track preview, without changing the project (no items, selection,
//! undo points, dirty state, or transport).
//!
//! One connection at a time holds the audition lease. Everything here runs on
//! REAPER's main thread; the audio thread only ever sees the preview register,
//! through its own native mutex.
//!
//! Ownership rules for the preview register:
//! - It lives in an `Arc`, so its address is stable while REAPER holds it, and
//!   it is never cloned (that would copy a live mutex).
//! - Its mutex is not recursive on macOS and Linux: lock it only for a field
//!   read or write, and never call REAPER while holding it.
//! - After `StopTrackPreview2` it is retired, not dropped: REAPER doesn't
//!   document that stopping waits for the audio thread.
//! - We play and stop with the low-level calls, not reaper-medium's session
//!   wrappers, which keep stale handles when playing fails.

use crate::log::log;
use crate::protocol::{
    self, RpcError, AUDITION_BUSY, AUDITION_INVALIDATED, COPY_FAILED, INVALID_SESSION,
    MEDIA_UNAVAILABLE, NOT_PLAYING, PREVIEW_FAILED, RECORDING, REVISION_CHANGED,
    STALE_GENERATION, UNSUPPORTED_CHAIN,
};
use crate::server::ConnId;
use crate::types::{
    AuditionOpenParams, AuditionOpened, AuditionPlayParams, AuditionPosition,
    AuditionPositionChanged, AuditionReason, AuditionSeekParams, AuditionSessionParams,
    AuditionState, AuditionStateChanged, AuditionStopParams, AuditionStopped, CopyAuditionFx,
    Empty,
};
use reaper_low::raw;
use reaper_medium::{
    FlexibleOwnedPcmSource, MediaTrack, OwnedPcmSource, OwnedPreviewRegister, PositionInSeconds,
    Reaper, ReaperMutex, ReaperVolumeValue,
};
use std::cell::RefCell;
use std::ffi::{c_char, CStr, CString};
use std::hash::{Hash, Hasher};
use std::path::Path;
use std::ptr::{null_mut, NonNull};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Register = Arc<ReaperMutex<OwnedPreviewRegister>>;

/// At most this often for position and revision-only notifications (20 Hz).
const NOTIFY_INTERVAL: Duration = Duration::from_millis(50);
/// How long a stopped register (and its source) is kept before it's dropped.
const RETIRE_AFTER: Duration = Duration::from_secs(2);
/// Regular audio files only: no projects, scripts, MIDI, or video.
const AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "wave", "bwf", "rf64", "w64", "aif", "aiff", "aifc", "caf", "flac", "mp3", "ogg",
    "oga", "opus", "wv", "m4a",
];

// Counters for `debug.stats`, so leaks show up across platforms.
static ACTIVE_PREVIEWS: AtomicU64 = AtomicU64::new(0);
static SOURCES_CREATED: AtomicU64 = AtomicU64::new(0);
static SOURCES_DESTROYED: AtomicU64 = AtomicU64::new(0);
static SUPERSEDED: AtomicU64 = AtomicU64::new(0);
static DETACHED: AtomicU64 = AtomicU64::new(0);

pub struct Counters {
    pub active_previews: u64,
    pub sources_created: u64,
    pub sources_destroyed: u64,
    pub superseded: u64,
    pub detached_on_track_delete: u64,
}

pub fn counters() -> Counters {
    Counters {
        active_previews: ACTIVE_PREVIEWS.load(Ordering::Relaxed),
        sources_created: SOURCES_CREATED.load(Ordering::Relaxed),
        sources_destroyed: SOURCES_DESTROYED.load(Ordering::Relaxed),
        superseded: SUPERSEDED.load(Ordering::Relaxed),
        detached_on_track_delete: DETACHED.load(Ordering::Relaxed),
    }
}

/// The latest generation `conn` used in `session`, if it holds that lease.
pub fn high_water(conn: ConnId, session: &str) -> Option<u64> {
    with_audition(|audition| {
        audition
            .lease
            .as_ref()
            .filter(|lease| lease.conn == conn && lease.session == session && lease.invalid.is_none())
            .map(|lease| lease.high_water)
    })
    .flatten()
}

/// Counts a call answered `superseded` without running.
pub fn count_superseded() {
    SUPERSEDED.fetch_add(1, Ordering::Relaxed);
}

struct Preview {
    register: Register,
    generation: u64,
    /// The range, in seconds into the file.
    start: f64,
    end: f64,
    looped: bool,
    /// The file's sample rate, for rounding to frames.
    rate: f64,
}

impl Preview {
    fn raw(&self) -> *mut raw::preview_register_t {
        let register: &raw::preview_register_t = self.register.as_ref().as_ref();
        register as *const _ as *mut _
    }

    fn length(&self) -> f64 {
        self.end - self.start
    }

    /// Seconds into the section, read under the register's mutex.
    fn cur_pos(&self) -> f64 {
        match self.register.lock() {
            Ok(register) => register.cur_pos().get(),
            Err(_) => 0.0,
        }
    }
}

struct Lease {
    conn: ConnId,
    session: String,
    project: *mut raw::ReaProject,
    epoch: String,
    track: *mut raw::MediaTrack,
    high_water: u64,
    /// Generation of the latest state the owner was told about.
    generation: u64,
    revision: String,
    /// A revision change not yet sent.
    revision_due: bool,
    last_revision_sent: Option<Instant>,
    invalid: Option<AuditionReason>,
    preview: Option<Preview>,
    position: f64,
    /// When a position was last sent, and which; play and seek clear only the
    /// value, so the 20 Hz limit holds across them.
    last_position_at: Option<Instant>,
    last_position_value: Option<f64>,
    /// The track's GUID, rechecked every tick in case REAPER reuses the pointer.
    track_guid: String,
    /// A preview of this lease is quarantined: REAPER hasn't confirmed it
    /// stopped, so the lease never reports `stopped` or closes until it does.
    unconfirmed: bool,
}

impl Lease {
    fn state(&self) -> AuditionState {
        if self.invalid.is_some() {
            AuditionState::Invalidated
        } else if self.preview.is_some() || self.unconfirmed {
            // Not known to be silent until REAPER confirms the stop.
            AuditionState::Playing
        } else {
            AuditionState::Stopped
        }
    }

    fn state_changed(&self, reason: AuditionReason) -> String {
        protocol::notification(
            "audition.stateChanged",
            &AuditionStateChanged {
                session: self.session.clone(),
                generation: self.generation,
                revision: self.revision.clone(),
                state: self.state(),
                position_sec: self.position,
                reason,
            },
        )
    }
}

struct Epoch {
    project: usize,
    path: String,
    changes: i32,
    id: String,
}

/// A preview REAPER didn't confirm stopping while its track still exists.
/// Its register stays allocated and counted as active; `StopTrackPreview2` is
/// retried every tick.
struct Quarantined {
    project: *mut raw::ReaProject,
    track: *mut raw::MediaTrack,
    track_guid: String,
    conn: ConnId,
    session: String,
    preview: Preview,
}

/// Previews that are no longer playing, or may not be.
#[derive(Default)]
struct Parked {
    /// Confirmed stopped; dropped after `RETIRE_AFTER`.
    retired: Vec<(Register, Instant)>,
    /// Stop not confirmed; no new preview starts while any is here.
    quarantine: Vec<Quarantined>,
}

/// How a stop went.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Stopped {
    /// Nothing was playing.
    Idle,
    Confirmed,
    /// `StopTrackPreview2` failed; the preview is quarantined.
    Unconfirmed,
}

/// The native calls a stop depends on, swappable so tests can force a
/// failed stop without REAPER.
#[derive(Clone, Copy)]
struct Native {
    project_valid: fn(*mut raw::ReaProject) -> bool,
    /// Whether the bound track is still there: the pointer is valid in the
    /// project and still has the bound GUID.
    track_bound: fn(*mut raw::ReaProject, *mut raw::MediaTrack, &str) -> bool,
    stop: fn(*mut raw::ReaProject, *mut raw::preview_register_t) -> i32,
}

fn reaper_track_bound(project: *mut raw::ReaProject, track: *mut raw::MediaTrack, guid: &str) -> bool {
    track_valid(project, track) && track_guid_of(track) == guid
}

fn reaper_stop(project: *mut raw::ReaProject, register: *mut raw::preview_register_t) -> i32 {
    unsafe { Reaper::get().low().StopTrackPreview2(project, register) }
}

thread_local! {
    static NATIVE: std::cell::Cell<Native> = const {
        std::cell::Cell::new(Native { project_valid, track_bound: reaper_track_bound, stop: reaper_stop })
    };
}

#[derive(Default)]
struct Audition {
    lease: Option<Lease>,
    /// The last session each owner closed, so a repeated close succeeds.
    last_closed: std::collections::HashMap<ConnId, String>,
    parked: Parked,
    epoch: Option<Epoch>,
    /// REAPER is exiting: every preview was stopped and leaked, and nothing
    /// may touch REAPER or the state again.
    exiting: bool,
}

impl Audition {
    /// Leaks every register rather than dropping it: REAPER's audio thread
    /// may still hold one, and dropping one calls into REAPER, which may be
    /// gone.
    fn leak_native(&mut self) {
        if let Some(preview) = self.lease.as_mut().and_then(|lease| lease.preview.take()) {
            std::mem::forget(preview.register);
        }
        for (register, _) in self.parked.retired.drain(..) {
            std::mem::forget(register);
        }
        for entry in self.parked.quarantine.drain(..) {
            std::mem::forget(entry.preview.register);
        }
    }
}

impl Drop for Audition {
    /// Runs when the thread's storage is torn down. On Windows that happens
    /// while the DLL unloads, after REAPER has shut down, so native preview
    /// state must never be freed here.
    fn drop(&mut self) {
        self.leak_native();
    }
}

thread_local! {
    static AUDITION: RefCell<Audition> = RefCell::new(Audition::default());
}

/// Runs `f` on the state, unless it can't be had: REAPER is exiting, this
/// thread's storage is already torn down, or the state is in use further up
/// the stack. Paths that can run during exit use this, never a plain borrow,
/// so they can't panic where no panic can unwind.
fn with_audition<R>(f: impl FnOnce(&mut Audition) -> R) -> Option<R> {
    AUDITION
        .try_with(|cell| {
            let mut audition = cell.try_borrow_mut().ok()?;
            (!audition.exiting).then(|| f(&mut audition))
        })
        .ok()
        .flatten()
}

/// True once REAPER is exiting, or when the state can't be had at all.
fn unavailable() -> bool {
    AUDITION
        .try_with(|cell| cell.try_borrow().map_or(true, |audition| audition.exiting))
        .unwrap_or(true)
}

/// The error for calls that arrive as REAPER exits.
fn exiting_error() -> RpcError {
    invalidated_error(AuditionReason::Shutdown)
}

/// Notifications to send once the state is no longer borrowed.
type Outgoing = Vec<(ConnId, String)>;

fn flush(outgoing: Outgoing) {
    for (conn, text) in outgoing {
        crate::bridge::send(conn, text);
    }
}

fn random_id(prefix: &str) -> String {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{prefix}{hex}")
}

fn reason_error(error: &protocol::AppError, reason: &str) -> RpcError {
    RpcError::reason(error, reason)
}

fn invalid_params(message: &str, reason: &str) -> RpcError {
    RpcError::invalid_params(message).with_data(serde_json::json!({ "reason": reason }))
}

fn reason_name(reason: AuditionReason) -> &'static str {
    match reason {
        AuditionReason::Play => "play",
        AuditionReason::Seek => "seek",
        AuditionReason::Stop => "stop",
        AuditionReason::Ended => "ended",
        AuditionReason::RevisionChanged => "revisionChanged",
        AuditionReason::PreviewFailed => "previewFailed",
        AuditionReason::Closed => "closed",
        AuditionReason::ProjectChanged => "projectChanged",
        AuditionReason::TrackDeleted => "trackDeleted",
        AuditionReason::Recording => "recording",
        AuditionReason::Shutdown => "shutdown",
    }
}

fn invalidated_error(reason: AuditionReason) -> RpcError {
    match reason {
        AuditionReason::Recording => reason_error(&RECORDING, "recording"),
        other => reason_error(&AUDITION_INVALIDATED, reason_name(other)),
    }
}

// ---------------------------------------------------------------------------
// The current project, and its epoch id

fn current_project() -> (*mut raw::ReaProject, String) {
    let low = Reaper::get().low();
    let mut buffer = [0 as c_char; 4096];
    let project = unsafe { low.EnumProjects(-1, buffer.as_mut_ptr(), buffer.len() as i32) };
    let path = unsafe { CStr::from_ptr(buffer.as_ptr()) }.to_string_lossy().into_owned();
    (project, path)
}

fn recording() -> bool {
    unsafe { Reaper::get().low().GetPlayStateEx(null_mut()) & 4 != 0 }
}

/// The current project's id. A new one is issued when a different project
/// becomes current, its path changes, or its change count goes backwards (a
/// reload), so an id never outlives the project state it was issued for.
pub fn project_id() -> String {
    let (project, path) = current_project();
    let changes = unsafe { Reaper::get().low().GetProjectStateChangeCount(project) };
    AUDITION.with_borrow_mut(|audition| {
        let stale = match &audition.epoch {
            Some(epoch) => {
                epoch.project != project as usize || epoch.path != path || changes < epoch.changes
            }
            None => true,
        };
        if stale {
            audition.epoch = Some(Epoch {
                project: project as usize,
                path,
                changes,
                id: random_id("p"),
            });
        }
        let epoch = audition.epoch.as_mut().expect("just set");
        epoch.changes = changes;
        epoch.id.clone()
    })
}

// ---------------------------------------------------------------------------
// Tracks and the chain revision

fn track_by_guid(project: *mut raw::ReaProject, guid: &str) -> Option<*mut raw::MediaTrack> {
    let reaper = Reaper::get();
    let low = reaper.low();
    let wanted = guid.to_ascii_uppercase();
    let count = unsafe { low.CountTracks(project) };
    (0..count).find_map(|index| unsafe {
        let track = low.GetTrack(project, index);
        let guid = low.GetTrackGUID(track).as_ref()?;
        let text = reaper.guid_to_string(guid).to_str().to_ascii_uppercase();
        (text == wanted).then_some(track)
    })
}

/// The GUID of `track`, which must have been validated first.
fn track_guid_of(track: *mut raw::MediaTrack) -> String {
    let reaper = Reaper::get();
    match unsafe { reaper.low().GetTrackGUID(track).as_ref() } {
        Some(guid) => reaper.guid_to_string(guid).to_str().to_ascii_uppercase(),
        None => String::new(),
    }
}

fn track_valid(project: *mut raw::ReaProject, track: *mut raw::MediaTrack) -> bool {
    unsafe { Reaper::get().low().ValidatePtr2(project, track.cast(), c"MediaTrack*".as_ptr()) }
}

fn project_valid(project: *mut raw::ReaProject) -> bool {
    unsafe { Reaper::get().low().ValidatePtr2(null_mut(), project.cast(), c"ReaProject*".as_ptr()) }
}

fn fx_guid(guid: *mut raw::GUID) -> String {
    match unsafe { guid.as_ref() } {
        Some(guid) => Reaper::get().guid_to_string(guid).to_str().to_owned(),
        None => String::new(),
    }
}

/// The chain's revision: the project's change count, and the track's FX in
/// order with their bypass and offline state.
///
/// # Safety
/// `track` must be valid in `project`.
unsafe fn revision(project: *mut raw::ReaProject, track: *mut raw::MediaTrack) -> String {
    let low = Reaper::get().low();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    low.GetProjectStateChangeCount(project).hash(&mut hasher);
    let count = low.TrackFX_GetCount(track);
    count.hash(&mut hasher);
    for fx in 0..count {
        fx_guid(low.TrackFX_GetFXGUID(track, fx)).hash(&mut hasher);
        low.TrackFX_GetEnabled(track, fx).hash(&mut hasher);
        low.TrackFX_GetOffline(track, fx).hash(&mut hasher);
    }
    format!("r{:016x}", hasher.finish())
}

// ---------------------------------------------------------------------------
// Sources

/// A source we created and still own; destroyed on drop unless taken.
struct Owned(*mut raw::PCM_source);

impl Owned {
    fn new(source: *mut raw::PCM_source) -> Option<Self> {
        if source.is_null() {
            return None;
        }
        SOURCES_CREATED.fetch_add(1, Ordering::Relaxed);
        Some(Self(source))
    }

    /// Hands the source over; the new owner counts its destruction.
    fn into_owned(self) -> OwnedPcmSource {
        let source = std::mem::ManuallyDrop::new(self).0;
        unsafe { OwnedPcmSource::from_raw(NonNull::new_unchecked(source)) }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { Reaper::get().low().PCM_Source_Destroy(self.0) };
        SOURCES_DESTROYED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Checks a path is an existing local regular audio file and returns its
/// canonical form. Errors never include the path.
pub fn check_audio_path(path: &str) -> Result<CString, RpcError> {
    let lower = path.to_ascii_lowercase();
    if path.contains("://") || lower.starts_with("file:") {
        return Err(invalid_params("path must be a local file path, not a URL", "notLocal"));
    }
    if path.starts_with("\\\\") || path.starts_with("//") {
        return Err(invalid_params("UNC and device paths aren't supported", "notLocal"));
    }
    if !Path::new(path).is_absolute() {
        return Err(invalid_params("path must be absolute", "notAbsolute"));
    }
    let extension = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    if !extension.is_some_and(|extension| AUDIO_EXTENSIONS.contains(&extension.as_str())) {
        return Err(invalid_params("path must be an audio file", "notAudio"));
    }
    let canonical = std::fs::canonicalize(path)
        .map_err(|_| reason_error(&MEDIA_UNAVAILABLE, "notFound"))?;
    let metadata = std::fs::metadata(&canonical)
        .map_err(|_| reason_error(&MEDIA_UNAVAILABLE, "notFound"))?;
    if !metadata.is_file() {
        return Err(reason_error(&MEDIA_UNAVAILABLE, "notRegularFile"));
    }
    let canonical = canonical
        .into_os_string()
        .into_string()
        .map_err(|_| reason_error(&MEDIA_UNAVAILABLE, "unreadable"))?;
    // Windows canonical paths are verbatim (`\\?\C:\...`); REAPER wants the plain form.
    let canonical = canonical.strip_prefix(r"\\?\").map(str::to_owned).unwrap_or(canonical);
    CString::new(canonical).map_err(|_| invalid_params("path must not contain NUL", "badPath"))
}

fn round_to_frame(seconds: f64, rate: f64) -> f64 {
    (seconds * rate).round() / rate
}

/// The chunk that makes a `SECTION` source play `start..end` of `child`,
/// minus the `<SOURCE SECTION` first line.
pub fn section_chunk(start: f64, length: f64, child_type: &str, child_state: &str) -> String {
    let mut chunk = format!("LENGTH {length:.12}\nSTARTPOS {start:.12}\nOVERLAP 0\n<SOURCE {child_type}\n");
    for line in child_state.lines().filter(|line| !line.trim().is_empty()) {
        chunk.push_str(line);
        chunk.push('\n');
    }
    chunk.push_str(">\n>\n");
    chunk
}

struct Built {
    section: Owned,
    start: f64,
    end: f64,
    rate: f64,
}

/// Opens `path` and wraps `start..end` of it in a `SECTION` source.
fn build_source(path: &CStr, start: f64, end: f64) -> Result<Built, RpcError> {
    let low = Reaper::get().low();
    let file = Owned::new(unsafe { low.PCM_Source_CreateFromFileEx(path.as_ptr(), true) })
        .ok_or_else(|| reason_error(&MEDIA_UNAVAILABLE, "unreadable"))?;
    let mut type_buffer = [0 as c_char; 64];
    unsafe { low.GetMediaSourceType(file.0, type_buffer.as_mut_ptr(), type_buffer.len() as i32) };
    let child_type = unsafe { CStr::from_ptr(type_buffer.as_ptr()) }.to_string_lossy().into_owned();
    let channels = unsafe { low.GetMediaSourceNumChannels(file.0) };
    let rate = unsafe { low.GetMediaSourceSampleRate(file.0) } as f64;
    let mut in_qn = false;
    let total = unsafe { low.GetMediaSourceLength(file.0, &mut in_qn) };
    let not_audio = ["", "EMPTY", "MIDI", "VIDEO", "SECTION"];
    if not_audio.contains(&child_type.as_str()) || channels <= 0 || rate <= 0.0 || in_qn {
        return Err(reason_error(&MEDIA_UNAVAILABLE, "notAudio"));
    }
    if !(start.is_finite() && end.is_finite()) {
        return Err(invalid_params("startSec and endSec must be finite", "badRange"));
    }
    let start = round_to_frame(start, rate);
    let mut end = round_to_frame(end, rate);
    // Rounding may land a hair past the end of the file.
    let frame = 1.0 / rate;
    if end > total && end - total <= frame {
        end = total;
    }
    if !(start >= 0.0 && start < end && end <= total) {
        return Err(invalid_params(
            "need 0 <= startSec < endSec <= the file's length",
            "badRange",
        ));
    }

    let child_state = unsafe { source_state(file.0) };
    let chunk = section_chunk(start, end - start, &child_type, &child_state);
    let section = Owned::new(unsafe { low.PCM_Source_CreateFromType(c"SECTION".as_ptr()) })
        .ok_or_else(|| reason_error(&PREVIEW_FAILED, "sectionCreate"))?;
    let mut buffer: Vec<u8> = chunk.into_bytes();
    for byte in &mut buffer {
        if *byte == b'\n' {
            *byte = 0;
        }
    }
    let loaded = unsafe {
        reaper_low::load_pcm_source_state_from_buf(
            section.0,
            c"<SOURCE SECTION".as_ptr(),
            buffer.as_mut_ptr(),
            buffer.len() as i32,
        )
    };
    if loaded < 0 {
        return Err(reason_error(&PREVIEW_FAILED, "sectionLoad"));
    }
    // Read the section back: it must be exactly the range asked for.
    let mut section_qn = false;
    let length = unsafe { low.GetMediaSourceLength(section.0, &mut section_qn) };
    if section_qn || (length - (end - start)).abs() > frame {
        log!("audition: SECTION readback length {length}, wanted {}", end - start);
        return Err(reason_error(&PREVIEW_FAILED, "sectionReadback"));
    }
    drop(file);
    // The proof that REAPER parsed it: its own serialization of the section.
    let state = unsafe { source_state(section.0) };
    // File paths stay out of diagnostics.
    let summary: Vec<&str> = state.lines().filter(|line| !line.trim_start().starts_with("FILE")).collect();
    log!("audition: SECTION {length:.6}s: {}", summary.join(" | "));
    Ok(Built { section, start, end, rate })
}

/// A source's state chunk, one line per line.
///
/// # Safety
/// `source` must be a valid source.
unsafe fn source_state(source: *mut raw::PCM_source) -> String {
    let heap = reaper_low::create_heap_buf();
    let size = reaper_low::save_pcm_source_state_to_heap_buf(source, heap);
    let mut buffer = vec![0u8; size.max(0) as usize];
    reaper_low::copy_heap_buf_to_buf(heap, buffer.as_mut_ptr());
    for byte in &mut buffer {
        if *byte == 0 {
            *byte = b'\n';
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

// ---------------------------------------------------------------------------
// Playing and stopping

/// What REAPER says about stopping a preview.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum NativeStop {
    /// `StopTrackPreview2` succeeded, or the project is gone (closing a
    /// project stops its previews; never stop against a stale one).
    Stopped,
    /// `StopTrackPreview2` failed, and the bound project is still open but
    /// the bound track is verifiably gone (its pointer is invalid, or now
    /// belongs to a track with another GUID). Deleting a track removes its
    /// preview, so nothing plays, but REAPER never said when it let go of
    /// the register.
    Detached,
    /// `StopTrackPreview2` failed with the bound project and track still
    /// there (a tab switch never gets further than this).
    Failed,
}

fn native_stop(
    project: *mut raw::ReaProject,
    track: *mut raw::MediaTrack,
    guid: &str,
    preview: &Preview,
) -> NativeStop {
    let native = NATIVE.get();
    // A closed project is checked first: never stop through a dead pointer.
    if !(native.project_valid)(project) || (native.stop)(project, preview.raw()) != 0 {
        NativeStop::Stopped
    } else if !(native.track_bound)(project, track, guid) {
        NativeStop::Detached
    } else {
        NativeStop::Failed
    }
}

/// A preview whose track was deleted under it: no longer active, but its
/// register is leaked rather than freed, as REAPER might still hold it.
fn detach(preview: Preview) {
    ACTIVE_PREVIEWS.fetch_sub(1, Ordering::Relaxed);
    DETACHED.fetch_add(1, Ordering::Relaxed);
    if !cfg!(test) {
        log!("audition: the preview's track was deleted; leaking its register");
    }
    std::mem::forget(preview.register);
}

/// Stops the lease's preview, if any. A confirmed stop retires the register;
/// a track deleted under it detaches it; any other failure quarantines it,
/// still counted as active.
fn stop_preview(lease: &mut Lease, parked: &mut Parked) -> Stopped {
    let Some(preview) = lease.preview.take() else {
        return Stopped::Idle;
    };
    lease.position = (lease.position).clamp(preview.start, preview.end);
    match native_stop(lease.project, lease.track, &lease.track_guid, &preview) {
        NativeStop::Stopped => {
            ACTIVE_PREVIEWS.fetch_sub(1, Ordering::Relaxed);
            parked.retired.push((preview.register, Instant::now()));
            Stopped::Confirmed
        }
        NativeStop::Detached => {
            detach(preview);
            Stopped::Confirmed
        }
        NativeStop::Failed => {
            if !cfg!(test) {
                log!("audition: StopTrackPreview2 failed; quarantining the preview");
            }
            lease.unconfirmed = true;
            parked.quarantine.push(Quarantined {
                project: lease.project,
                track: lease.track,
                track_guid: lease.track_guid.clone(),
                conn: lease.conn,
                session: lease.session.clone(),
                preview,
            });
            Stopped::Unconfirmed
        }
    }
}

/// Retries quarantined stops. Returns the (connection, session) of each one
/// now confirmed (stopped, or its track since deleted).
fn retry_quarantine(parked: &mut Parked) -> Vec<(ConnId, String)> {
    let mut confirmed = Vec::new();
    let mut still = Vec::new();
    for entry in parked.quarantine.drain(..) {
        match native_stop(entry.project, entry.track, &entry.track_guid, &entry.preview) {
            NativeStop::Stopped => {
                ACTIVE_PREVIEWS.fetch_sub(1, Ordering::Relaxed);
                parked.retired.push((entry.preview.register, Instant::now()));
                confirmed.push((entry.conn, entry.session));
            }
            NativeStop::Detached => {
                detach(entry.preview);
                confirmed.push((entry.conn, entry.session));
            }
            NativeStop::Failed => still.push(entry),
        }
    }
    parked.quarantine = still;
    confirmed
}

fn stop_unconfirmed() -> RpcError {
    reason_error(&PREVIEW_FAILED, "stopUnconfirmed")
}

/// Drops registers retired long enough ago, destroying their sources.
fn reap(parked: &mut Parked) {
    parked.retired.retain(|(register, since)| {
        if since.elapsed() < RETIRE_AFTER {
            return true;
        }
        // Take the source out under the lock, but destroy it after: never call
        // REAPER while holding the register's mutex.
        let source = match register.lock() {
            Ok(mut register) => register.set_src(None),
            Err(_) => return true,
        };
        if let Some(source) = source {
            drop(source);
            SOURCES_DESTROYED.fetch_add(1, Ordering::Relaxed);
        }
        false
    });
}

/// Marks the lease unusable, stopping any preview, and tells the owner.
fn invalidate(lease: &mut Lease, parked: &mut Parked, reason: AuditionReason, outgoing: &mut Outgoing) {
    if lease.invalid.is_some() {
        return;
    }
    stop_preview(lease, parked);
    lease.invalid = Some(reason);
    outgoing.push((lease.conn, lease.state_changed(reason)));
}

/// Checks the lease's project, track, and the recording state now.
fn check_live(lease: &mut Lease, parked: &mut Parked, outgoing: &mut Outgoing) {
    if lease.invalid.is_some() {
        return;
    }
    let reason = if recording() {
        Some(AuditionReason::Recording)
    } else if !project_valid(lease.project) || project_id_now() != lease.epoch {
        Some(AuditionReason::ProjectChanged)
    } else if !track_valid(lease.project, lease.track) || track_guid_of(lease.track) != lease.track_guid {
        Some(AuditionReason::TrackDeleted)
    } else {
        None
    };
    if let Some(reason) = reason {
        invalidate(lease, parked, reason, outgoing);
    }
}

/// `project_id` for use while `AUDITION` is borrowed.
fn project_id_now() -> String {
    // The epoch is refreshed at the start of every tick and of every call.
    EPOCH_CACHE.try_with(|cache| cache.borrow().clone()).unwrap_or_default()
}

thread_local! {
    /// The epoch id as of the last refresh, readable while `AUDITION` is borrowed.
    static EPOCH_CACHE: RefCell<String> = const { RefCell::new(String::new()) };
}

fn refresh_epoch() -> String {
    let id = project_id();
    let _ = EPOCH_CACHE.try_with(|cache| cache.borrow_mut().clone_from(&id));
    id
}

/// Runs `f` on the caller's lease after the usual checks.
fn with_lease<R>(
    conn: ConnId,
    session: &str,
    usable: bool,
    f: impl FnOnce(&mut Lease, &mut Parked, &mut Outgoing) -> Result<R, RpcError>,
) -> Result<R, RpcError> {
    if unavailable() {
        return Err(exiting_error());
    }
    refresh_epoch();
    let mut outgoing = Outgoing::new();
    let result = AUDITION.with_borrow_mut(|audition| {
        let Audition { lease, parked, .. } = audition;
        let lease = lease
            .as_mut()
            .filter(|lease| lease.conn == conn && lease.session == session)
            .ok_or_else(|| reason_error(&INVALID_SESSION, "invalidSession"))?;
        if usable {
            check_live(lease, parked, &mut outgoing);
            if let Some(reason) = lease.invalid {
                return Err(invalidated_error(reason));
            }
        }
        f(lease, parked, &mut outgoing)
    });
    flush(outgoing);
    result
}

// ---------------------------------------------------------------------------
// Methods

/// `audition.open` needs no lease to be held.
fn check_free(audition: &Audition) -> Result<(), RpcError> {
    match audition.lease {
        Some(_) => Err(reason_error(&AUDITION_BUSY, "busy")),
        None => Ok(()),
    }
}

pub fn open(conn: ConnId, params: AuditionOpenParams) -> Result<AuditionOpened, RpcError> {
    if unavailable() {
        return Err(exiting_error());
    }
    let epoch = refresh_epoch();
    if recording() {
        return Err(reason_error(&RECORDING, "recording"));
    }
    AUDITION.with_borrow(check_free)?;
    if params.project != epoch {
        return Err(reason_error(&AUDITION_INVALIDATED, "projectChanged"));
    }
    let (project, _) = current_project();
    let track = track_by_guid(project, &params.track_guid)
        .ok_or_else(|| reason_error(&AUDITION_INVALIDATED, "trackDeleted"))?;
    let revision = unsafe { revision(project, track) };
    let flags = unsafe { Reaper::get().low().GetMediaTrackInfo_Value(track, c"I_PERFFLAGS".as_ptr()) };
    let session = random_id("s");
    AUDITION.with_borrow_mut(|audition| {
        audition.lease = Some(Lease {
            conn,
            session: session.clone(),
            project,
            epoch,
            track,
            high_water: 0,
            generation: 0,
            revision: revision.clone(),
            revision_due: false,
            last_revision_sent: None,
            invalid: None,
            preview: None,
            position: 0.0,
            last_position_at: None,
            last_position_value: None,
            track_guid: params.track_guid.to_ascii_uppercase(),
            unconfirmed: false,
        });
        audition.last_closed.remove(&conn);
    });
    log!("conn {conn}: opened audition {session}");
    Ok(AuditionOpened {
        session,
        generation: 0,
        revision,
        prevents_anticipative_fx: prevents_anticipative_fx(flags),
    })
}

/// Whether a track's `I_PERFFLAGS` turn anticipative FX processing off (bit 2).
fn prevents_anticipative_fx(perf_flags: f64) -> bool {
    (perf_flags as i32) & 2 != 0
}

pub fn play(conn: ConnId, params: AuditionPlayParams) -> Result<AuditionPosition, RpcError> {
    if !(params.gain.is_finite() && (0.0..=1.0).contains(&params.gain)) {
        return Err(invalid_params("gain must be from 0 to 1", "badGain"));
    }
    with_lease(conn, &params.session, true, |lease, parked, outgoing| {
        if params.generation <= lease.high_water {
            return Err(reason_error(&STALE_GENERATION, "staleGeneration"));
        }
        // Accepted: the generation is used now, whatever happens next.
        lease.high_water = params.generation;
        lease.generation = params.generation;
        match start_preview(lease, parked, &params) {
            Ok(position) => {
                outgoing.push((lease.conn, lease.state_changed(AuditionReason::Play)));
                Ok(AuditionPosition {
                    generation: params.generation,
                    position_sec: position,
                })
            }
            Err(error) => Err(failed_play(lease, parked, error, outgoing)),
        }
    })
}

/// After an accepted play failed: silences what was playing and reports
/// `stopped`/`previewFailed`, unless silence isn't confirmed. Then nothing
/// claims `stopped`, and the answer is `stopUnconfirmed` whatever went wrong
/// first. Returns the error to answer with.
fn failed_play(lease: &mut Lease, parked: &mut Parked, error: RpcError, outgoing: &mut Outgoing) -> RpcError {
    stop_preview(lease, parked);
    if lease.unconfirmed {
        return stop_unconfirmed();
    }
    // This lease is silent; say so even if another session's stop (a closed
    // connection's) is what blocked the new preview.
    outgoing.push((lease.conn, lease.state_changed(AuditionReason::PreviewFailed)));
    if parked.quarantine.is_empty() {
        error
    } else {
        stop_unconfirmed()
    }
}

/// Builds the new preview, stops the old one, and starts the new one.
/// Returns the start position.
fn start_preview(lease: &mut Lease, parked: &mut Parked, params: &AuditionPlayParams) -> Result<f64, RpcError> {
    if !parked.quarantine.is_empty() {
        return Err(stop_unconfirmed());
    }
    let path = check_audio_path(&params.path)?;
    let built = build_source(&path, params.start_sec, params.end_sec)?;
    let mut register = OwnedPreviewRegister::new();
    let start = built.start;
    register.set_src(Some(FlexibleOwnedPcmSource::Reaper(built.section.into_owned())));
    register.set_volume(ReaperVolumeValue::new_panic(params.gain));
    register.set_cur_pos(PositionInSeconds::ZERO);
    register.set_looped(params.looped);
    register.set_out_chan(-1);
    register.set_preview_track(MediaTrack::new(lease.track));
    let preview = Preview {
        register: Arc::new(ReaperMutex::new(register)),
        generation: params.generation,
        start,
        end: built.end,
        looped: params.looped,
        rate: built.rate,
    };
    // Replace what's playing, but never start while a stop is unconfirmed.
    if stop_preview(lease, parked) == Stopped::Unconfirmed {
        parked.retired.push((preview.register, Instant::now() - RETIRE_AFTER));
        return Err(stop_unconfirmed());
    }
    lease.position = start;
    lease.last_position_value = None;
    let played = unsafe {
        Reaper::get()
            .low()
            .PlayTrackPreview2Ex(lease.project, preview.raw(), 0, -1.0)
    };
    if played == 0 {
        // Never registered, so nothing else can be reading it.
        parked.retired.push((preview.register, Instant::now() - RETIRE_AFTER));
        return Err(reason_error(&PREVIEW_FAILED, "previewFailed"));
    }
    ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
    lease.preview = Some(preview);
    Ok(start)
}

pub fn seek(conn: ConnId, params: AuditionSeekParams) -> Result<AuditionPosition, RpcError> {
    with_lease(conn, &params.session, true, |lease, _, outgoing| {
        let Some(preview) = &lease.preview else {
            return Err(reason_error(&NOT_PLAYING, "notPlaying"));
        };
        if params.generation != preview.generation {
            return Err(reason_error(&STALE_GENERATION, "staleGeneration"));
        }
        if !params.position_sec.is_finite() {
            return Err(invalid_params("positionSec must be finite", "badPosition"));
        }
        let position = round_to_frame(params.position_sec, preview.rate);
        if !(position >= preview.start && position < preview.end) {
            return Err(invalid_params("positionSec must be inside the playing range", "badPosition"));
        }
        if let Ok(mut register) = preview.register.lock() {
            register.set_cur_pos(PositionInSeconds::new_panic(position - preview.start));
        }
        lease.position = position;
        lease.last_position_value = None;
        outgoing.push((lease.conn, lease.state_changed(AuditionReason::Seek)));
        Ok(AuditionPosition {
            generation: params.generation,
            position_sec: position,
        })
    })
}

pub fn stop(conn: ConnId, params: AuditionStopParams) -> Result<AuditionStopped, RpcError> {
    with_lease(conn, &params.session, false, |lease, parked, outgoing| {
        if params.generation < lease.high_water {
            return Err(reason_error(&STALE_GENERATION, "staleGeneration"));
        }
        // Every accepted stop moves the session to its generation, even when
        // idle, so later notifications carry it.
        lease.high_water = params.generation;
        lease.generation = params.generation;
        let stopped = stop_preview(lease, parked);
        if lease.unconfirmed {
            return Err(stop_unconfirmed());
        }
        if stopped == Stopped::Confirmed && lease.invalid.is_none() {
            outgoing.push((lease.conn, lease.state_changed(AuditionReason::Stop)));
        }
        Ok(AuditionStopped {
            generation: params.generation,
        })
    })
}

pub fn show_chain(conn: ConnId, params: AuditionSessionParams) -> Result<Empty, RpcError> {
    let track = with_lease(conn, &params.session, true, |lease, _, _| {
        let count = unsafe { Reaper::get().low().TrackFX_GetCount(lease.track) };
        if count <= 0 {
            return Err(reason_error(&UNSUPPORTED_CHAIN, "emptyChain"));
        }
        Ok(lease.track)
    })?;
    // Outside the borrow: showing a window can re-enter REAPER's hooks.
    unsafe { Reaper::get().low().TrackFX_Show(track, 0, 1) };
    Ok(Empty {})
}

pub fn close(conn: ConnId, params: AuditionSessionParams) -> Result<Empty, RpcError> {
    let mut outgoing = Outgoing::new();
    let result = with_audition(|audition| close_in(audition, conn, &params.session, &mut outgoing))
        .unwrap_or_else(|| Err(exiting_error()));
    flush(outgoing);
    result
}

/// `audition.close` on `audition`. While REAPER hasn't confirmed a stop, the
/// lease is kept and the answer is `stopUnconfirmed`: closing claims silence.
fn close_in(audition: &mut Audition, conn: ConnId, session: &str, outgoing: &mut Outgoing) -> Result<Empty, RpcError> {
    let owned = audition
        .lease
        .as_ref()
        .is_some_and(|lease| lease.conn == conn && lease.session == session);
    if !owned {
        let repeat = audition.last_closed.get(&conn).map(String::as_str) == Some(session);
        return if repeat {
            Ok(Empty {})
        } else {
            Err(reason_error(&INVALID_SESSION, "invalidSession"))
        };
    }
    let lease = audition.lease.as_mut().expect("checked above");
    stop_preview(lease, &mut audition.parked);
    if lease.unconfirmed {
        return Err(stop_unconfirmed());
    }
    let mut lease = audition.lease.take().expect("checked above");
    if lease.invalid.is_none() {
        lease.invalid = Some(AuditionReason::Closed);
        outgoing.push((lease.conn, lease.state_changed(AuditionReason::Closed)));
    }
    audition.last_closed.insert(conn, lease.session.clone());
    if !cfg!(test) {
        log!("conn {conn}: closed audition {}", lease.session);
    }
    Ok(Empty {})
}

/// Releases the lease of a connection that went away.
pub fn disconnected(conn: ConnId) {
    with_audition(|audition| {
        if audition.lease.as_ref().is_some_and(|lease| lease.conn == conn) {
            let mut lease = audition.lease.take().expect("checked above");
            stop_preview(&mut lease, &mut audition.parked);
            log!("conn {conn}: released audition {}", lease.session);
        }
        audition.last_closed.remove(&conn);
    });
}

/// Stops any preview as REAPER exits, and tells its owner. Registers are
/// leaked, not dropped: the audio device may still be running. Runs once:
/// afterwards every entry point is a no-op or refuses, so late timer ticks
/// and disconnects never call into a REAPER that is shutting down.
pub fn shutdown() {
    let mut outgoing = Outgoing::new();
    with_audition(|audition| {
        audition.exiting = true;
        if let Some(lease) = audition.lease.as_mut() {
            invalidate(lease, &mut audition.parked, AuditionReason::Shutdown, &mut outgoing);
        }
        audition.leak_native();
    });
    flush(outgoing);
}

/// Stops REAPER has now confirmed: the lease may report `stopped` again, and
/// its owner is told.
fn apply_confirmed(lease: &mut Lease, confirmed: &[(ConnId, String)], outgoing: &mut Outgoing) {
    let mine = confirmed
        .iter()
        .any(|(conn, session)| *conn == lease.conn && *session == lease.session);
    if !mine {
        return;
    }
    lease.unconfirmed = false;
    if lease.preview.is_none() && lease.invalid.is_none() {
        outgoing.push((lease.conn, lease.state_changed(AuditionReason::Stop)));
    }
}

/// Every timer tick: checks the lease is still good, reports position and
/// revision changes, notices the end of a range, and drops old registers.
pub fn tick() {
    if unavailable() {
        return;
    }
    refresh_epoch();
    let mut outgoing = Outgoing::new();
    with_audition(|audition| {
        let Audition { lease, parked, .. } = audition;
        reap(parked);
        let confirmed = retry_quarantine(parked);
        let Some(lease) = lease.as_mut() else {
            return;
        };
        apply_confirmed(lease, &confirmed, &mut outgoing);
        check_live(lease, parked, &mut outgoing);
        if lease.invalid.is_some() {
            return;
        }
        let now = Instant::now();
        if let Some(preview) = &lease.preview {
            let length = preview.length();
            let mut cur = preview.cur_pos();
            let ended = !preview.looped && cur >= length - 0.5 / preview.rate;
            if preview.looped && length > 0.0 {
                cur = cur.rem_euclid(length);
            }
            lease.position = round_to_frame(preview.start + cur.min(length), preview.rate);
            if ended {
                lease.position = preview.end;
                // Unconfirmed: reported once the retried stop succeeds.
                if stop_preview(lease, parked) == Stopped::Confirmed {
                    outgoing.push((lease.conn, lease.state_changed(AuditionReason::Ended)));
                }
            } else {
                let changed = lease.last_position_value != Some(lease.position);
                let allowed = lease.last_position_at.is_none_or(|at| now - at >= NOTIFY_INTERVAL);
                if changed && allowed {
                    lease.last_position_at = Some(now);
                    lease.last_position_value = Some(lease.position);
                    let params = AuditionPositionChanged {
                        session: lease.session.clone(),
                        generation: lease.generation,
                        position_sec: lease.position,
                    };
                    outgoing.push((lease.conn, protocol::notification("audition.positionChanged", &params)));
                }
            }
        }
        let current = unsafe { revision(lease.project, lease.track) };
        if current != lease.revision {
            lease.revision = current;
            lease.revision_due = true;
        }
        let may_send = lease
            .last_revision_sent
            .is_none_or(|at| now - at >= NOTIFY_INTERVAL);
        if lease.revision_due && may_send {
            lease.revision_due = false;
            lease.last_revision_sent = Some(now);
            outgoing.push((lease.conn, lease.state_changed(AuditionReason::RevisionChanged)));
        }
    });
    flush(outgoing);
}

// ---------------------------------------------------------------------------
// Copying the chain to a take, for `items.insert`

/// The audition chain, checked and ready to copy.
pub struct Chain {
    track: *mut raw::MediaTrack,
    fx: Vec<FxInfo>,
}

#[derive(PartialEq, Debug)]
struct FxInfo {
    name: String,
    enabled: bool,
    offline: bool,
}

/// # Safety
/// `track` must be valid.
unsafe fn chain_fx(track: *mut raw::MediaTrack) -> Vec<FxInfo> {
    let low = Reaper::get().low();
    (0..low.TrackFX_GetCount(track))
        .map(|fx| {
            let mut name = [0 as c_char; 512];
            low.TrackFX_GetFXName(track, fx, name.as_mut_ptr(), name.len() as i32);
            FxInfo {
                name: CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned(),
                enabled: low.TrackFX_GetEnabled(track, fx),
                offline: low.TrackFX_GetOffline(track, fx),
            }
        })
        .collect()
}

/// # Safety
/// `take` must be valid.
unsafe fn take_fx(take: *mut raw::MediaItem_Take, from: i32) -> Vec<FxInfo> {
    let low = Reaper::get().low();
    (from..low.TakeFX_GetCount(take))
        .map(|fx| {
            let mut name = [0 as c_char; 512];
            low.TakeFX_GetFXName(take, fx, name.as_mut_ptr(), name.len() as i32);
            FxInfo {
                name: CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned(),
                enabled: low.TakeFX_GetEnabled(take, fx),
                offline: low.TakeFX_GetOffline(take, fx),
            }
        })
        .collect()
}

/// Checks `copyAuditionFx` right before the insert's undo block: the caller
/// owns the live lease, nothing is recording, the revision is current, and
/// the destination isn't the audition track.
pub fn prepare_copy(
    conn: ConnId,
    copy: &CopyAuditionFx,
    destination: *mut raw::MediaTrack,
) -> Result<Chain, RpcError> {
    if recording() {
        return Err(reason_error(&RECORDING, "recording"));
    }
    with_lease(conn, &copy.session, true, |lease, _, _| {
        if destination == lease.track {
            return Err(invalid_params(
                "the destination track must not be the audition track",
                "auditionTrack",
            ));
        }
        let current = unsafe { revision(lease.project, lease.track) };
        if current != copy.revision {
            return Err(reason_error(&REVISION_CHANGED, "revisionChanged"));
        }
        let low = Reaper::get().low();
        let count = unsafe { low.TrackFX_GetCount(lease.track) };
        let kinds: Vec<Option<String>> = (0..count)
            .map(|fx| {
                let mut kind = [0 as c_char; 64];
                let known = unsafe {
                    low.TrackFX_GetNamedConfigParm(lease.track, fx, c"fx_type".as_ptr(), kind.as_mut_ptr(), kind.len() as i32)
                };
                known.then(|| unsafe { CStr::from_ptr(kind.as_ptr()) }.to_string_lossy().into_owned())
            })
            .collect();
        check_copyable(&kinds)?;
        Ok(Chain {
            track: lease.track,
            fx: unsafe { chain_fx(lease.track) },
        })
    })
}

/// Whether a chain of FX of these types (None: unknown) can be copied: it
/// must not be empty, and containers aren't supported yet. Checked before the
/// undo block, so a refused copy changes nothing.
fn check_copyable(kinds: &[Option<String>]) -> Result<(), RpcError> {
    if kinds.is_empty() {
        return Err(reason_error(&UNSUPPORTED_CHAIN, "emptyChain"));
    }
    let container = kinds
        .iter()
        .flatten()
        .any(|kind| kind.eq_ignore_ascii_case("Container"));
    if container {
        return Err(reason_error(&UNSUPPORTED_CHAIN, "unsupportedChain"));
    }
    Ok(())
}

/// Copies the chain onto `take`, after any FX it has, and checks the result:
/// the same FX in the same order with the same bypass and offline state, and
/// the audition chain unchanged. Returns how many FX were copied.
///
/// # Safety
/// `take` must be valid; call inside the insert's undo block.
pub unsafe fn copy_chain(chain: &Chain, take: *mut raw::MediaItem_Take) -> Result<usize, RpcError> {
    let low = Reaper::get().low();
    let base = low.TakeFX_GetCount(take);
    for (index, _) in chain.fx.iter().enumerate() {
        low.TrackFX_CopyToTake(chain.track, index as i32, take, base + index as i32, false);
    }
    let copied = take_fx(take, base);
    let source = chain_fx(chain.track);
    if copied != chain.fx || source != chain.fx {
        log!(
            "audition: FX copy mismatch: {} on the take, {} wanted, source {}",
            copied.len(),
            chain.fx.len(),
            source.len()
        );
        return Err(reason_error(&COPY_FAILED, "copyFailed"));
    }
    Ok(copied.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_chunk_wraps_the_child() {
        let chunk = section_chunk(0.5, 1.25, "WAVE", "FILE \"/a b.wav\"\n");
        assert_eq!(
            chunk,
            "LENGTH 1.250000000000\nSTARTPOS 0.500000000000\nOVERLAP 0\n<SOURCE WAVE\nFILE \"/a b.wav\"\n>\n>\n"
        );
    }

    #[test]
    fn frames_round_to_nearest() {
        assert_eq!(round_to_frame(0.0000101, 48000.0), 0.0);
        assert_eq!(round_to_frame(1.0 / 48000.0 * 0.6, 48000.0), 1.0 / 48000.0);
    }

    /// An absolute path on this platform: `/a/b` here, `C:\\a\\b` on Windows.
    fn abs(path: &str) -> String {
        if cfg!(windows) {
            format!("C:{}", path.replace('/', "\\"))
        } else {
            path.to_owned()
        }
    }

    #[test]
    fn paths_are_checked_before_the_file_system() {
        let reason = |path: &str| check_audio_path(path).unwrap_err().data.unwrap()["reason"].clone();
        assert_eq!(reason("https://example.com/a.wav"), "notLocal");
        assert_eq!(reason("file:///a.wav"), "notLocal");
        assert_eq!(reason("\\\\server\\share\\a.wav"), "notLocal");
        assert_eq!(reason("relative/a.wav"), "notAbsolute");
        assert_eq!(reason(&abs("/tmp/project.rpp")), "notAudio");
        assert_eq!(reason(&abs("/tmp/script.lua")), "notAudio");
        assert_eq!(reason(&abs("/definitely/not/here.wav")), "notFound");
    }

    #[test]
    fn errors_never_carry_paths() {
        let error = check_audio_path(&abs("/secret/place/x.wav")).unwrap_err();
        assert!(!error.message.contains("secret"));
        assert!(!error.data.unwrap().to_string().contains("secret"));
    }

    #[test]
    fn empty_and_container_chains_are_refused_before_copying() {
        let reason = |kinds: &[Option<String>]| check_copyable(kinds).unwrap_err().data.unwrap()["reason"].clone();
        // The last FX removed: the fresh revision is current, but there's nothing to copy.
        assert_eq!(check_copyable(&[]).unwrap_err().code, UNSUPPORTED_CHAIN.code);
        assert_eq!(reason(&[]), "emptyChain");
        assert_eq!(reason(&[Some("VST3".into()), Some("Container".into())]), "unsupportedChain");
        assert!(check_copyable(&[Some("JS".into()), None]).is_ok());
    }

    // A fake REAPER for stops: whether `StopTrackPreview2` succeeds.
    thread_local! {
        static STOP_RESULT: std::cell::Cell<i32> = const { std::cell::Cell::new(1) };
        static TRACK_ALIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
        /// The GUID the track pointer has now, for pointer-reuse cases.
        static BOUND_GUID: RefCell<String> = const { RefCell::new(String::new()) };
    }

    fn fake_stop(_: *mut raw::ReaProject, _: *mut raw::preview_register_t) -> i32 {
        STOP_RESULT.get()
    }

    /// Serializes the tests that count `ACTIVE_PREVIEWS`, a process-wide counter.
    static COUNTER: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn fake_native() {
        NATIVE.set(Native {
            project_valid: |_| true,
            track_bound: |_, _, guid| TRACK_ALIVE.get() && guid == BOUND_GUID.with_borrow(|bound| bound.clone()),
            stop: fake_stop,
        });
        TRACK_ALIVE.set(true);
        BOUND_GUID.with_borrow_mut(|bound| *bound = "{T}".into());
    }

    fn preview(generation: u64) -> Preview {
        Preview {
            register: Arc::new(ReaperMutex::new(OwnedPreviewRegister::new())),
            generation,
            start: 1.0,
            end: 2.0,
            looped: true,
            rate: 48000.0,
        }
    }

    fn lease() -> Lease {
        Lease {
            conn: 1,
            session: "s".into(),
            // Never dereferenced: the fake native calls ignore them.
            project: NonNull::dangling().as_ptr(),
            epoch: "p".into(),
            track: NonNull::dangling().as_ptr(),
            high_water: 1,
            generation: 1,
            revision: "r".into(),
            revision_due: false,
            last_revision_sent: None,
            invalid: None,
            preview: Some(preview(1)),
            position: 1.5,
            last_position_at: None,
            last_position_value: None,
            track_guid: "{T}".into(),
            unconfirmed: false,
        }
    }

    #[test]
    fn a_failed_stop_is_quarantined_not_reported_as_stopped() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        let mut parked = Parked::default();
        let mut lease = lease();
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        let active = ACTIVE_PREVIEWS.load(Ordering::Relaxed);

        STOP_RESULT.set(0);
        assert_eq!(stop_preview(&mut lease, &mut parked), Stopped::Unconfirmed);
        // Still counted as playing, kept allocated, and nothing retired.
        assert_eq!(ACTIVE_PREVIEWS.load(Ordering::Relaxed), active);
        assert_eq!(parked.quarantine.len(), 1);
        assert!(parked.retired.is_empty());
        // Retrying while REAPER still refuses changes nothing.
        assert!(retry_quarantine(&mut parked).is_empty());
        assert_eq!(parked.quarantine.len(), 1);

        // Once REAPER confirms, it's retired and no longer counted.
        STOP_RESULT.set(1);
        assert_eq!(retry_quarantine(&mut parked), vec![(1, "s".to_owned())]);
        assert!(parked.quarantine.is_empty());
        assert_eq!(parked.retired.len(), 1);
        assert_eq!(ACTIVE_PREVIEWS.load(Ordering::Relaxed), active - 1);
    }

    #[test]
    fn a_confirmed_stop_retires_and_an_idle_one_is_idle() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        STOP_RESULT.set(1);
        let mut parked = Parked::default();
        let mut lease = lease();
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        assert_eq!(stop_preview(&mut lease, &mut parked), Stopped::Confirmed);
        assert_eq!(parked.retired.len(), 1);
        assert_eq!(stop_preview(&mut lease, &mut parked), Stopped::Idle);
    }

    #[test]
    fn a_closed_lease_reports_invalidated() {
        let mut lease = lease();
        lease.preview = None;
        lease.invalid = Some(AuditionReason::Closed);
        let note: serde_json::Value = serde_json::from_str(&lease.state_changed(AuditionReason::Closed)).unwrap();
        assert_eq!(note["params"]["state"], "invalidated");
        assert_eq!(note["params"]["reason"], "closed");
    }

    fn states(outgoing: &Outgoing) -> Vec<(String, String)> {
        outgoing
            .iter()
            .map(|(_, text)| {
                let note: serde_json::Value = serde_json::from_str(text).unwrap();
                (
                    note["params"]["state"].as_str().unwrap_or_default().to_owned(),
                    note["params"]["reason"].as_str().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }

    /// Retries the quarantine as a tick does, with REAPER now confirming.
    fn confirm(lease: &mut Lease, parked: &mut Parked, outgoing: &mut Outgoing) {
        STOP_RESULT.set(1);
        let confirmed = retry_quarantine(parked);
        apply_confirmed(lease, &confirmed, outgoing);
    }

    #[test]
    fn failed_stop_during_replacement_play_claims_no_silence() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        let mut parked = Parked::default();
        let mut lease = lease();
        let mut outgoing = Outgoing::new();
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        STOP_RESULT.set(0);
        // The replacement failed for its own reason; the stop of loop A failed too.
        let original = reason_error(&MEDIA_UNAVAILABLE, "notFound");
        let error = failed_play(&mut lease, &mut parked, original, &mut outgoing);
        assert_eq!(error.code, PREVIEW_FAILED.code);
        assert_eq!(error.data.unwrap()["reason"], "stopUnconfirmed");
        assert!(outgoing.is_empty(), "{:?}", states(&outgoing));
        assert_eq!(lease.state(), AuditionState::Playing);

        confirm(&mut lease, &mut parked, &mut outgoing);
        assert_eq!(states(&outgoing), vec![("stopped".to_owned(), "stop".to_owned())]);
        assert_eq!(lease.state(), AuditionState::Stopped);
    }

    #[test]
    fn failed_play_with_confirmed_silence_reports_preview_failed() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        STOP_RESULT.set(1);
        let mut parked = Parked::default();
        let mut lease = lease();
        let mut outgoing = Outgoing::new();
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        let original = reason_error(&MEDIA_UNAVAILABLE, "notFound");
        let error = failed_play(&mut lease, &mut parked, original, &mut outgoing);
        assert_eq!(error.code, MEDIA_UNAVAILABLE.code);
        assert_eq!(states(&outgoing), vec![("stopped".to_owned(), "previewFailed".to_owned())]);
    }

    #[test]
    fn revision_events_never_say_stopped_while_quarantined() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        let mut parked = Parked::default();
        let mut lease = lease();
        let mut outgoing = Outgoing::new();
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        STOP_RESULT.set(0);
        assert_eq!(stop_preview(&mut lease, &mut parked), Stopped::Unconfirmed);
        // A revision-only tick while REAPER still refuses.
        assert!(retry_quarantine(&mut parked).is_empty());
        outgoing.push((lease.conn, lease.state_changed(AuditionReason::RevisionChanged)));
        assert_eq!(states(&outgoing), vec![("playing".to_owned(), "revisionChanged".to_owned())]);

        outgoing.clear();
        confirm(&mut lease, &mut parked, &mut outgoing);
        outgoing.push((lease.conn, lease.state_changed(AuditionReason::RevisionChanged)));
        assert_eq!(
            states(&outgoing),
            vec![
                ("stopped".to_owned(), "stop".to_owned()),
                ("stopped".to_owned(), "revisionChanged".to_owned()),
            ]
        );
    }

    #[test]
    fn close_waits_for_a_confirmed_stop() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        let mut audition = Audition::default();
        audition.lease = Some(lease());
        let mut outgoing = Outgoing::new();
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        STOP_RESULT.set(0);
        let error = close_in(&mut audition, 1, "s", &mut outgoing).unwrap_err();
        assert_eq!(error.data.unwrap()["reason"], "stopUnconfirmed");
        assert!(outgoing.is_empty());
        assert!(audition.lease.is_some(), "the lease is kept");
        // Still unconfirmed: closing again is still refused.
        assert!(close_in(&mut audition, 1, "s", &mut outgoing).is_err());

        let Audition { lease, parked, .. } = &mut audition;
        confirm(lease.as_mut().unwrap(), parked, &mut outgoing);
        assert_eq!(states(&outgoing), vec![("stopped".to_owned(), "stop".to_owned())]);
        outgoing.clear();
        close_in(&mut audition, 1, "s", &mut outgoing).unwrap();
        assert_eq!(states(&outgoing), vec![("invalidated".to_owned(), "closed".to_owned())]);
        assert!(audition.lease.is_none());
        // Repeating the close by its owner succeeds.
        close_in(&mut audition, 1, "s", &mut outgoing).unwrap();
    }

    #[test]
    fn a_track_deleted_mid_play_releases_the_lease_cleanly() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        let mut audition = Audition::default();
        audition.lease = Some(lease());
        let mut outgoing = Outgoing::new();
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        let active = ACTIVE_PREVIEWS.load(Ordering::Relaxed);
        let detached = DETACHED.load(Ordering::Relaxed);

        // The user deletes the track: REAPER drops its preview, so the stop
        // finds nothing to stop.
        TRACK_ALIVE.set(false);
        STOP_RESULT.set(0);
        let Audition { lease, parked, .. } = &mut audition;
        invalidate(lease.as_mut().unwrap(), parked, AuditionReason::TrackDeleted, &mut outgoing);
        assert_eq!(states(&outgoing), vec![("invalidated".to_owned(), "trackDeleted".to_owned())]);
        assert_eq!(ACTIVE_PREVIEWS.load(Ordering::Relaxed), active - 1);
        assert_eq!(DETACHED.load(Ordering::Relaxed), detached + 1);
        assert!(parked.quarantine.is_empty(), "no latch");
        assert!(!lease.as_ref().unwrap().unconfirmed);

        // The client closes and binds another track.
        outgoing.clear();
        close_in(&mut audition, 1, "s", &mut outgoing).unwrap();
        assert!(check_free(&audition).is_ok());
        assert!(audition.parked.quarantine.is_empty(), "new previews may start");
    }

    #[test]
    fn a_quarantined_preview_whose_track_is_then_deleted_is_released() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        let mut parked = Parked::default();
        let mut lease = lease();
        let mut outgoing = Outgoing::new();
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        let active = ACTIVE_PREVIEWS.load(Ordering::Relaxed);
        STOP_RESULT.set(0);
        assert_eq!(stop_preview(&mut lease, &mut parked), Stopped::Unconfirmed);
        TRACK_ALIVE.set(false);
        let confirmed = retry_quarantine(&mut parked);
        apply_confirmed(&mut lease, &confirmed, &mut outgoing);
        assert!(parked.quarantine.is_empty());
        assert!(!lease.unconfirmed);
        assert_eq!(ACTIVE_PREVIEWS.load(Ordering::Relaxed), active - 1);
    }

    #[test]
    fn open_is_busy_only_while_a_lease_is_held() {
        let mut audition = Audition::default();
        assert!(check_free(&audition).is_ok());
        audition.lease = Some(lease());
        assert_eq!(check_free(&audition).unwrap_err().code, AUDITION_BUSY.code);
    }

    #[test]
    fn a_reused_track_pointer_counts_as_deleted() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        let mut parked = Parked::default();
        let mut lease = lease();
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        STOP_RESULT.set(0);
        // The pointer is valid again, but for another track.
        BOUND_GUID.with_borrow_mut(|bound| *bound = "{OTHER}".into());
        assert_eq!(stop_preview(&mut lease, &mut parked), Stopped::Confirmed);
        assert!(parked.quarantine.is_empty());
        assert!(!lease.unconfirmed);
    }

    #[test]
    fn a_live_bound_track_that_refuses_to_stop_is_never_detached() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        let mut parked = Parked::default();
        let mut lease = lease();
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        let detached = DETACHED.load(Ordering::Relaxed);
        STOP_RESULT.set(0);
        // As after a tab switch: the bound project and track are both alive.
        assert_eq!(stop_preview(&mut lease, &mut parked), Stopped::Unconfirmed);
        assert_eq!(parked.quarantine.len(), 1);
        assert_eq!(DETACHED.load(Ordering::Relaxed), detached);
    }

    #[test]
    fn anticipative_fx_is_read_from_the_second_performance_bit() {
        assert!(!prevents_anticipative_fx(0.0));
        // Bit 1 is "no media buffering", a different option.
        assert!(!prevents_anticipative_fx(1.0));
        assert!(prevents_anticipative_fx(2.0));
        assert!(prevents_anticipative_fx(3.0));
        assert!(prevents_anticipative_fx(6.0));
        assert!(!prevents_anticipative_fx(4.0));
    }

    fn session(name: &str) -> AuditionSessionParams {
        AuditionSessionParams { session: name.into() }
    }

    #[test]
    fn shutdown_stops_once_leaks_the_register_and_fences_every_entry_point() {
        let _counter = COUNTER.lock().unwrap_or_else(|e| e.into_inner());
        fake_native();
        let lease = lease();
        let register = lease.preview.as_ref().expect("playing").register.clone();
        AUDITION.with_borrow_mut(|audition| audition.lease = Some(lease));
        ACTIVE_PREVIEWS.fetch_add(1, Ordering::Relaxed);
        let active = ACTIVE_PREVIEWS.load(Ordering::Relaxed);

        shutdown();
        assert_eq!(ACTIVE_PREVIEWS.load(Ordering::Relaxed), active - 1);
        AUDITION.with_borrow(|audition| {
            assert!(audition.exiting);
            let lease = audition.lease.as_ref().expect("kept, invalidated");
            assert_eq!(lease.invalid, Some(AuditionReason::Shutdown));
            assert!(lease.preview.is_none());
            assert!(audition.parked.retired.is_empty());
        });
        // Leaked, not dropped: ours plus the one never freed.
        assert_eq!(Arc::strong_count(&register), 2);

        // Without a REAPER, any native call here would panic: none is made.
        shutdown();
        tick();
        disconnected(1);
        assert!(AUDITION.with_borrow(|audition| audition.lease.is_some()));
        assert_eq!(high_water(1, "s"), None);
        let refused = close(1, session("s")).unwrap_err();
        assert_eq!(refused.code, AUDITION_INVALIDATED.code);
        assert_eq!(ACTIVE_PREVIEWS.load(Ordering::Relaxed), active - 1);
    }

    #[test]
    fn dropping_the_state_leaks_registers_instead_of_freeing_them() {
        let mut audition = Audition::default();
        let lease = lease();
        let playing = lease.preview.as_ref().expect("playing").register.clone();
        audition.lease = Some(lease);
        let retired = preview(2).register;
        audition.parked.retired.push((retired.clone(), Instant::now()));
        let quarantined = preview(3);
        let held = quarantined.register.clone();
        audition.parked.quarantine.push(Quarantined {
            project: NonNull::dangling().as_ptr(),
            track: NonNull::dangling().as_ptr(),
            track_guid: "{T}".into(),
            conn: 1,
            session: "s".into(),
            preview: quarantined,
        });

        drop(audition);
        for register in [&playing, &retired, &held] {
            assert_eq!(Arc::strong_count(register), 2);
        }
    }

    #[test]
    fn exit_paths_survive_torn_down_thread_storage() {
        use std::sync::atomic::AtomicBool;
        static TORN_DOWN: AtomicBool = AtomicBool::new(false);
        static FINISHED: AtomicBool = AtomicBool::new(false);

        /// Runs the exit paths from a thread-local destructor, after the
        /// state's own storage is gone, as happens on Windows during unload.
        struct Late;
        impl Drop for Late {
            fn drop(&mut self) {
                TORN_DOWN.store(AUDITION.try_with(|_| ()).is_err(), Ordering::SeqCst);
                shutdown();
                disconnected(1);
                tick();
                let _ = high_water(1, "s");
                let _ = close(1, session("s"));
                let _ = project_id_now();
                FINISHED.store(true, Ordering::SeqCst);
            }
        }
        thread_local! {
            static LATE: Late = const { Late };
        }

        std::thread::spawn(|| {
            // Destructors run in reverse order, so `Late` runs after these.
            LATE.with(|_| ());
            AUDITION.with(|_| ());
            EPOCH_CACHE.with(|_| ());
        })
        .join()
        .expect("no panic");
        assert!(TORN_DOWN.load(Ordering::SeqCst), "the state was torn down first");
        assert!(FINISHED.load(Ordering::SeqCst));
    }
}
