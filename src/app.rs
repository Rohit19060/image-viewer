use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    ops::Range,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    time::Instant,
};

use gpui::{
    App, ClickEvent, Context, ElementId, FocusHandle, IntoElement, KeyDownEvent, ListAlignment,
    ListState, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ObjectFit,
    PathPromptOptions, Render, RenderImage, ScrollHandle, SharedString, UniformListScrollHandle,
    Window, div, img, list, point, prelude::*, px, rgb, rgba, uniform_list,
};

use crate::{
    config,
    db,
    db::{CachedMetadata, DbCommand, DbEvent, MediaRecord, MetadataUpdate},
    metadata::{self, MetadataEvent, MetadataProgress},
    organizer::{
        self, ApplyEvent, ApplyMode, ApplyPlan, Dimension, Group, MediaInfo, TEMPLATES,
    },
    decode::{PREVIEW_MAX, PREVIEW_MIN},
    dupes::{
        self, DupEvent, DupProgress, DupeGroup, DupeMode, PHASE_DONE, PHASE_GROUPING, PHASE_HASHING,
    },
    scan::{self, FolderNode, MediaEntry, MediaKind, ScanEvent, ScanResult},
    shell,
    thumbs::{
        PreviewRequest, PreviewResult, ThumbCache, ThumbRequest, ThumbResult, spawn_preview_decode,
        spawn_thumb_workers,
    },
};

const SIDEBAR_WIDTH: f32 = 264.0;
const CELL_WIDTH: f32 = 168.0;
const CELL_GAP: f32 = 12.0;
const THUMB_SIZE: f32 = 168.0;
const ROW_HEIGHT: f32 = 204.0;
const SCROLLBAR_WIDTH: f32 = 12.0;
const MAX_THUMBS: usize = 512;
/// Spinning disks need a modest number of readers; more workers just add seeks.
const THUMB_WORKERS: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Filter {
    All,
    Folder(PathBuf),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewMode {
    Gallery,
    Duplicates,
    Organizer,
}

#[derive(Clone, Debug)]
enum OrgRow {
    Header(usize),
    Images { group: usize, row: usize },
}

#[derive(Clone, Debug)]
enum OrgEdit {
    Photo(Dimension),
    Group { dimension: Dimension, key: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortDir {
    Asc,
    Desc,
}

impl SortDir {
    fn glyph(self) -> &'static str {
        match self {
            Self::Asc => "↑",
            Self::Desc => "↓",
        }
    }

    fn toggle(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GallerySort {
    Name,
    DateModified,
    Size,
    Type,
}

impl GallerySort {
    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::DateModified => "Date",
            Self::Size => "Size",
            Self::Type => "Type",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DupeSort {
    WastedSpace,
    GroupSize,
    Name,
}

impl DupeSort {
    fn label(self) -> &'static str {
        match self {
            Self::WastedSpace => "Wasted space",
            Self::GroupSize => "Group size",
            Self::Name => "Name",
        }
    }
}

#[derive(Debug)]
enum RemoveEvent {
    Done {
        moved: Vec<PathBuf>,
        errors: Vec<(PathBuf, String)>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScrollbarKind {
    Gallery,
    Duplicates,
    Organizer,
}

#[derive(Clone)]
enum ScrollTarget {
    Handle(ScrollHandle),
    List(ListState),
}

impl ScrollTarget {
    fn geometry(&self) -> Option<ScrollbarGeometry> {
        scrollbar_geometry(self)
    }

    fn set_offset(&self, offset: f32) {
        match self {
            Self::Handle(handle) => {
                handle.set_offset(point(px(0.0), px(-offset)));
            }
            Self::List(state) => {
                state.set_offset_from_scrollbar(point(px(0.0), px(-offset)));
            }
        }
    }

    fn begin_drag(&self) {
        if let Self::List(state) = self {
            state.scrollbar_drag_started();
        }
    }

    fn end_drag(&self) {
        if let Self::List(state) = self {
            state.scrollbar_drag_ended();
        }
    }
}

#[derive(Clone, Copy)]
struct ScrollDrag {
    kind: ScrollbarKind,
    grab: f32,
}

struct ScrollbarGeometry {
    bounds_top: f32,
    viewport: f32,
    max_offset: f32,
    offset: f32,
    track: f32,
    thumb_height: f32,
    thumb_top: f32,
}

fn compute_columns(viewport_width: f32) -> usize {
    let available = viewport_width - SIDEBAR_WIDTH - 32.0 - SCROLLBAR_WIDTH;
    (((available + CELL_GAP) / (CELL_WIDTH + CELL_GAP)).floor() as usize).max(1)
}

/// Keys are computed once per item so large libraries never lowercase a file
/// name on every comparison. The second component is a stable tie-breaker.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum GalleryKey {
    Name(String, String),
    Modified(u64, String),
    Size(u64, String),
    Type(String, String),
}

fn gallery_sort_key(entry: &MediaEntry, key: GallerySort) -> GalleryKey {
    let name = entry
        .path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let tie = entry.path.to_string_lossy().into_owned();
    match key {
        GallerySort::Name => GalleryKey::Name(name, tie),
        GallerySort::DateModified => GalleryKey::Modified(entry.modified, tie),
        GallerySort::Size => GalleryKey::Size(entry.size, tie),
        GallerySort::Type => {
            GalleryKey::Type(file_extension(&entry.path).to_ascii_lowercase(), tie)
        }
    }
}

/// Sorts positions into `entries` rather than the entries themselves, keeping
/// every index-based consumer (preview, thumbnails, duplicate scan) valid.
fn sort_visible_entries(
    visible: &mut [usize],
    entries: &[MediaEntry],
    key: GallerySort,
    dir: SortDir,
) {
    let mut keyed: Vec<(GalleryKey, usize)> = visible
        .iter()
        .map(|&index| (gallery_sort_key(&entries[index], key), index))
        .collect();
    keyed.sort_by(|a, b| {
        let ordering = a.0.cmp(&b.0);
        if dir == SortDir::Desc {
            ordering.reverse()
        } else {
            ordering
        }
    });
    for (slot, (_, index)) in visible.iter_mut().zip(keyed) {
        *slot = index;
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum DupeKey {
    Wasted(u64, String),
    Count(usize, String),
    Name(String, String),
}

fn dupe_group_wasted(group: &DupeGroup) -> u64 {
    let total: u64 = group.files.iter().map(|file| file.size).sum();
    let largest = group.files.iter().map(|file| file.size).max().unwrap_or(0);
    total.saturating_sub(largest)
}

fn dupe_sort_key(group: &DupeGroup, key: DupeSort) -> DupeKey {
    let first = group.files.first();
    let tie = first
        .map(|file| file.path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = first
        .and_then(|file| file.path.file_name())
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    match key {
        DupeSort::WastedSpace => DupeKey::Wasted(dupe_group_wasted(group), tie),
        DupeSort::GroupSize => DupeKey::Count(group.files.len(), tie),
        DupeSort::Name => DupeKey::Name(name, tie),
    }
}

fn sort_dupe_groups(groups: &mut Vec<DupeGroup>, key: DupeSort, dir: SortDir) {
    let mut keyed: Vec<(DupeKey, DupeGroup)> = std::mem::take(groups)
        .into_iter()
        .map(|group| (dupe_sort_key(&group, key), group))
        .collect();
    keyed.sort_by(|a, b| {
        let ordering = a.0.cmp(&b.0);
        if dir == SortDir::Desc {
            ordering.reverse()
        } else {
            ordering
        }
    });
    *groups = keyed.into_iter().map(|(_, group)| group).collect();
}

/// Preview resolution for the current window, in physical pixels. The overlay
/// covers the whole window, so the long edge is what has to stay sharp.
fn preview_target_size(window: &Window) -> u32 {
    let viewport = window.viewport_size();
    let scale = window.scale_factor().max(1.0);
    let width = (f32::from(viewport.width) - 32.0).max(1.0) * scale;
    let height = (f32::from(viewport.height) - 48.0 - 32.0).max(1.0) * scale;
    let long_edge = width.max(height).round() as u32;
    long_edge.clamp(PREVIEW_MIN, PREVIEW_MAX)
}

fn scrollbar_geometry(target: &ScrollTarget) -> Option<ScrollbarGeometry> {
    let (bounds_top, viewport, max_offset, offset) = match target {
        ScrollTarget::Handle(handle) => {
            let bounds = handle.bounds();
            (
                f32::from(bounds.top()),
                f32::from(bounds.size.height),
                f32::from(handle.max_offset().height),
                -f32::from(handle.offset().y),
            )
        }
        ScrollTarget::List(state) => {
            let bounds = state.viewport_bounds();
            (
                f32::from(bounds.top()),
                f32::from(bounds.size.height),
                f32::from(state.max_offset_for_scrollbar().height),
                -f32::from(state.scroll_px_offset_for_scrollbar().y),
            )
        }
    };
    if viewport <= 0.0 || max_offset <= 0.0 {
        return None;
    }

    let content = viewport + max_offset;
    let thumb_height = (viewport * (viewport / content).clamp(0.0, 1.0)).clamp(24.0, viewport);
    let track = (viewport - thumb_height).max(1.0);
    let progress = (offset / max_offset).clamp(0.0, 1.0);

    Some(ScrollbarGeometry {
        bounds_top,
        viewport,
        max_offset,
        offset,
        track,
        thumb_height,
        thumb_top: bounds_top + progress * track,
    })
}

pub struct ImageViewer {
    root: Option<PathBuf>,
    entries: Vec<MediaEntry>,
    folders: Vec<FolderNode>,
    visible: Vec<usize>,
    filter: Filter,
    view: ViewMode,
    gallery_sort: GallerySort,
    gallery_dir: SortDir,
    dupe_sort: DupeSort,
    dupe_dir: SortDir,

    // Organizer state. `org_infos` is index-aligned with `entries`; overrides
    // travel with the path when the library is re-scanned.
    org_dimension: Dimension,
    org_groups: Vec<Group>,
    org_infos: Vec<MediaInfo>,
    org_rows: Vec<OrgRow>,
    org_columns: usize,
    org_list: ListState,
    org_selected: Option<usize>,
    org_edit: Option<OrgEdit>,
    org_edit_text: String,
    org_focus: FocusHandle,
    db_tx: Option<Sender<DbCommand>>,
    db_rx: Option<Receiver<DbEvent>>,

    // Async EXIF enrichment. The walk publishes entries immediately; this
    // worker fills in dates/GPS in batches and keeps the SQLite cache warm.
    meta_rx: Option<Receiver<MetadataEvent>>,
    meta_progress: Option<Arc<MetadataProgress>>,
    meta_paths: HashMap<PathBuf, usize>,
    meta_cache: HashMap<PathBuf, CachedMetadata>,
    meta_cache_ready: bool,
    metadata_pending: bool,
    scan_summary: String,
    last_meta_group_build: Option<Instant>,

    apply_template: usize,
    apply_mode: ApplyMode,
    apply_indices: Vec<usize>,
    apply_plan: Option<ApplyPlan>,
    apply_rx: Option<Receiver<ApplyEvent>>,
    apply_pending: bool,
    last_manifest: Option<PathBuf>,

    expanded: HashSet<PathBuf>,
    folders_with_children: HashSet<PathBuf>,

    status: String,
    scan_rx: Option<Receiver<ScanEvent>>,
    scan_files: usize,

    generation: u64,
    thumb_cache: ThumbCache,
    thumb_request_tx: Sender<ThumbRequest>,
    thumb_result_rx: Receiver<ThumbResult>,

    dupe_mode: DupeMode,
    dupe_groups: Vec<DupeGroup>,
    dupe_errors: usize,
    dupe_rx: Option<Receiver<DupEvent>>,
    dupe_progress: Option<Arc<DupProgress>>,
    last_progress: Option<(u8, u64, u64)>,

    remove_tx: Sender<RemoveEvent>,
    remove_rx: Option<Receiver<RemoveEvent>>,
    remove_pending: bool,
    confirm_remove: bool,

    preview: Option<usize>,
    preview_token: u64,
    preview_image: Option<(u64, Arc<RenderImage>)>,
    preview_failed: bool,
    preview_loading: bool,
    preview_request_tx: Sender<PreviewResult>,
    preview_result_rx: Receiver<PreviewResult>,

    grid_scroll: UniformListScrollHandle,
    dupes_list: ListState,
    scroll_drag: Option<ScrollDrag>,
    grid_version: u64,
    refresh_scheduled: Arc<AtomicBool>,
}

impl ImageViewer {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let (thumb_result_tx, thumb_result_rx) = channel();
        let thumb_request_tx = spawn_thumb_workers(
            config::io_threads(THUMB_WORKERS),
            thumb_result_tx,
        );
        let (remove_tx, remove_rx) = channel();
        let (preview_request_tx, preview_result_rx) = channel();
        let (db_result_tx, db_result_rx) = channel();
        let db_tx = db::spawn_db_worker(db_result_tx);
        let org_focus = cx.focus_handle();

        let this = Self {
            root: None,
            entries: Vec::new(),
            folders: Vec::new(),
            visible: Vec::new(),
            filter: Filter::All,
            view: ViewMode::Gallery,
            gallery_sort: GallerySort::Name,
            gallery_dir: SortDir::Asc,
            dupe_sort: DupeSort::WastedSpace,
            dupe_dir: SortDir::Desc,
            org_dimension: Dimension::Year,
            org_groups: Vec::new(),
            org_infos: Vec::new(),
            org_rows: Vec::new(),
            org_columns: 4,
            org_list: ListState::new(0, ListAlignment::Top, px(400.0)),
            org_selected: None,
            org_edit: None,
            org_edit_text: String::new(),
            org_focus,
            db_tx: Some(db_tx),
            db_rx: Some(db_result_rx),
            meta_rx: None,
            meta_progress: None,
            meta_paths: HashMap::new(),
            meta_cache: HashMap::new(),
            meta_cache_ready: false,
            metadata_pending: false,
            scan_summary: String::new(),
            last_meta_group_build: None,
            apply_template: 1,
            apply_mode: ApplyMode::Move,
            apply_indices: Vec::new(),
            apply_plan: None,
            apply_rx: None,
            apply_pending: false,
            last_manifest: None,
            expanded: HashSet::new(),
            folders_with_children: HashSet::new(),
            status: "Open a folder to begin.".to_string(),
            scan_rx: None,
            scan_files: 0,
            generation: 0,
            thumb_cache: ThumbCache::new(MAX_THUMBS),
            thumb_request_tx,
            thumb_result_rx,
            dupe_mode: DupeMode::Exact,
            dupe_groups: Vec::new(),
            dupe_errors: 0,
            dupe_rx: None,
            dupe_progress: None,
            last_progress: None,
            remove_tx,
            remove_rx: Some(remove_rx),
            remove_pending: false,
            confirm_remove: false,
            preview: None,
            preview_token: 0,
            preview_image: None,
            preview_failed: false,
            preview_loading: false,
            preview_request_tx,
            preview_result_rx,
            grid_scroll: UniformListScrollHandle::new(),
            dupes_list: ListState::new(0, ListAlignment::Top, px(400.0)),
            scroll_drag: None,
            grid_version: 0,
            refresh_scheduled: Arc::new(AtomicBool::new(false)),
        };

        this
    }

    /// Drain the worker channels. Called from `render`, so every state change
    /// stays on the UI thread and no background task ever borrows this entity.
    fn poll(&mut self, cx: &mut Context<Self>) {
        let mut dirty = false;

        while let Some(event) = self.scan_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                ScanEvent::Progress(files) => {
                    self.scan_files = files;
                    self.status = format!("Scanning… {} files", format_count(files));
                    dirty = true;
                }
                ScanEvent::Done(ScanResult {
                    entries,
                    folders,
                    stats,
                }) => {
                    self.entries = entries;
                    self.folders = folders;
                    self.rebuild_folder_index();
                    self.scan_files = stats.total_files;
                    self.scan_rx = None;
                    self.generation += 1;
                    self.thumb_cache.clear();
                    self.rebuild_visible();
                    self.sync_organizer_infos();
                    self.rebuild_organizer();
                    if let (Some(root), Some(db_tx)) = (self.root.clone(), self.db_tx.as_ref()) {
                        let records = self
                            .entries
                            .iter()
                            .map(|entry| MediaRecord {
                                path: entry.path.to_string_lossy().into_owned(),
                                size: entry.size as i64,
                                modified: entry.modified as i64,
                                kind: match entry.kind {
                                    MediaKind::Image => "image",
                                    MediaKind::Video => "video",
                                },
                                date_taken: entry.date_taken,
                                date_source: entry.date_source,
                                lat: entry.lat,
                                lon: entry.lon,
                                description: entry.description.clone(),
                            })
                            .collect();
                        let _ = db_tx.send(DbCommand::Open { root, records });
                    }
                    self.scan_summary = describe_scan(&stats);
                    self.status = self.scan_summary.clone();
                    self.maybe_start_metadata_index(cx);
                    dirty = true;
                }
            }
        }

        while let Some(event) = self.meta_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                MetadataEvent::Progress { done, total } => {
                    self.status = format!(
                        "Indexing metadata {} / {}",
                        format_count(done),
                        format_count(total)
                    );
                    dirty = true;
                }
                MetadataEvent::Ready { updates } => {
                    let mut persisted = Vec::with_capacity(updates.len());
                    for (path, details) in updates {
                        let Some(&index) = self.meta_paths.get(&path) else {
                            continue;
                        };
                        if let Some(entry) = self.entries.get_mut(index) {
                            entry.date_taken = details.date_taken;
                            entry.date_source = details.date_source;
                            entry.lat = details.lat;
                            entry.lon = details.lon;
                            entry.description = details.description.clone();
                        }
                        persisted.push(MetadataUpdate {
                            path: path.to_string_lossy().into_owned(),
                            date_taken: details.date_taken,
                            date_source: details.date_source.to_string(),
                            lat: details.lat,
                            lon: details.lon,
                            description: details.description,
                        });
                    }
                    if let Some(db_tx) = &self.db_tx {
                        let _ = db_tx.send(DbCommand::UpdateMetadata {
                            updates: persisted,
                        });
                    }
                    let due = self
                        .last_meta_group_build
                        .map(|instant| instant.elapsed().as_millis() >= 250)
                        .unwrap_or(true);
                    if due {
                        self.sync_organizer_infos();
                        self.rebuild_organizer();
                        self.last_meta_group_build = Some(Instant::now());
                    }
                    dirty = true;
                }
                MetadataEvent::Done => {
                    self.cancel_metadata();
                    self.sync_organizer_infos();
                    self.rebuild_organizer();
                    self.status = self.scan_summary.clone();
                    dirty = true;
                }
                MetadataEvent::Cancelled => {
                    self.cancel_metadata();
                    self.status = "Metadata indexing cancelled.".to_string();
                    dirty = true;
                }
                MetadataEvent::Failed(error) => {
                    self.cancel_metadata();
                    self.status = format!("Metadata indexing failed: {error}");
                    dirty = true;
                }
            }
        }

        while let Ok(result) = self.thumb_result_rx.try_recv() {
            match result {
                ThumbResult::Ready {
                    path,
                    generation,
                    image,
                } if generation == self.generation => {
                    self.thumb_cache.insert(path, image);
                    dirty = true;
                }
                ThumbResult::Failed {
                    path, generation, ..
                } if generation == self.generation => {
                    self.thumb_cache.mark_failed(path);
                    dirty = true;
                }
                _ => {}
            }
        }

        while let Ok(result) = self.preview_result_rx.try_recv() {
            match result {
                PreviewResult::Ready { token, image } if token == self.preview_token => {
                    self.preview_image = Some((token, image));
                    self.preview_failed = false;
                    self.preview_loading = false;
                    dirty = true;
                }
                PreviewResult::Failed { token, .. } if token == self.preview_token => {
                    self.preview_failed = true;
                    self.preview_loading = false;
                    dirty = true;
                }
                _ => {}
            }
        }

        while let Some(event) = self.dupe_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                DupEvent::Done(result) => {
                    self.dupe_groups = result.groups;
                    let (key, dir) = (self.dupe_sort, self.dupe_dir);
                    sort_dupe_groups(&mut self.dupe_groups, key, dir);
                    self.dupes_list.reset(self.dupe_groups.len());
                    self.dupe_errors = result.errors;
                    self.dupe_progress = None;
                    self.dupe_rx = None;
                    self.last_progress = None;
                    self.view = ViewMode::Duplicates;
                    self.status = if self.dupe_errors > 0 {
                        format!(
                            "Found {} duplicate groups ({} files could not be read).",
                            self.dupe_groups.len(),
                            self.dupe_errors
                        )
                    } else {
                        format!("Found {} duplicate groups.", self.dupe_groups.len())
                    };
                }
                DupEvent::Cancelled => {
                    self.dupe_progress = None;
                    self.dupe_rx = None;
                    self.last_progress = None;
                    self.status = "Duplicate scan cancelled.".to_string();
                }
                DupEvent::Failed(error) => {
                    self.dupe_progress = None;
                    self.dupe_rx = None;
                    self.last_progress = None;
                    self.status = format!("Duplicate scan failed: {error}");
                }
            }
            dirty = true;
        }

        if let Some(progress) = &self.dupe_progress {
            let snapshot = (progress.phase(), progress.done(), progress.total());
            if self.last_progress != Some(snapshot) {
                self.last_progress = Some(snapshot);
                dirty = true;
            }
        }

        while let Some(event) = self.db_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                DbEvent::MetadataLoaded { entries } => {
                    self.meta_cache = entries.into_iter().collect();
                    self.meta_cache_ready = true;
                    self.maybe_start_metadata_index(cx);
                }
                DbEvent::Loaded { assignments } => {
                    self.sync_organizer_infos();
                    let mut by_path: HashMap<PathBuf, usize> = HashMap::new();
                    for (index, entry) in self.entries.iter().enumerate() {
                        by_path.insert(entry.path.clone(), index);
                    }
                    for (path, dimension, value) in assignments {
                        if let (Some(&index), Some(dimension)) = (
                            by_path.get(&PathBuf::from(path)),
                            Dimension::from_key(&dimension),
                        ) {
                            if let Some(info) = self.org_infos.get_mut(index) {
                                info.overrides.insert(dimension, value);
                            }
                        }
                    }
                    self.rebuild_organizer();
                }
                DbEvent::Failed(error) => {
                    // A failed cache load must not stall enrichment forever.
                    self.meta_cache_ready = true;
                    self.status = format!("Library index error: {error}");
                }
            }
            dirty = true;
        }

        while let Some(event) = self.apply_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                ApplyEvent::Done {
                    applied,
                    errors,
                    manifest,
                } => {
                    self.apply_pending = false;
                    self.last_manifest = Some(manifest);
                    self.apply_plan = None;
                    self.apply_rx = None;
                    self.status = format!(
                        "Organized {applied} file{}{}.",
                        if applied == 1 { "" } else { "s" },
                        if errors.is_empty() {
                            String::new()
                        } else {
                            format!("; {} failed", errors.len())
                        }
                    );
                    if let Some(root) = self.root.clone() {
                        self.set_root(root, cx);
                    }
                }
                ApplyEvent::Failed(error) => {
                    self.apply_pending = false;
                    self.apply_plan = None;
                    self.apply_rx = None;
                    self.status = format!("Organize failed: {error}");
                }
            }
            dirty = true;
        }

        while let Some(event) = self.remove_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                RemoveEvent::Done { moved, errors } => {
                    for path in &moved {
                        self.thumb_cache.remove(path);
                    }
                    let moved_set: HashSet<PathBuf> = moved.into_iter().collect();
                    self.entries
                        .retain(|entry| !moved_set.contains(&entry.path));
                    for group in &mut self.dupe_groups {
                        group.files.retain(|file| !moved_set.contains(&file.path));
                    }
                    self.dupe_groups.retain(|group| group.files.len() > 1);
                    let (key, dir) = (self.dupe_sort, self.dupe_dir);
                    sort_dupe_groups(&mut self.dupe_groups, key, dir);
                    self.dupes_list.reset(self.dupe_groups.len());
                    if let Some(root) = self.root.clone() {
                        self.folders = scan::build_folders(&root, &self.entries);
                        self.rebuild_folder_index();
                    }
                    // Removing files invalidates the index map used by the
                    // metadata worker, so restart enrichment against the new set.
                    self.cancel_metadata();
                    self.rebuild_visible();
                    self.sync_organizer_infos();
                    self.rebuild_organizer();
                    self.remove_pending = false;
                    self.confirm_remove = false;
                    self.status = format!(
                        "Moved {} files to Recycle Bin{}.",
                        moved_set.len(),
                        if errors.is_empty() {
                            String::new()
                        } else {
                            format!("; {} failed", errors.len())
                        }
                    );
                }
            }
            dirty = true;
        }

        if dirty {
            cx.notify();
        }
    }

    fn cancel_metadata(&mut self) {
        if let Some(progress) = &self.meta_progress {
            progress.cancel();
        }
        self.meta_rx = None;
        self.meta_progress = None;
        self.meta_paths.clear();
        self.metadata_pending = false;
        self.last_meta_group_build = None;
    }

    /// Start EXIF enrichment once both the fast walk and the SQLite cache
    /// snapshot are available. Stale batches are dropped by `cancel_metadata`.
    fn maybe_start_metadata_index(&mut self, cx: &mut Context<Self>) {
        if self.metadata_pending
            || self.meta_rx.is_some()
            || self.scan_rx.is_some()
            || !self.meta_cache_ready
            || self.entries.is_empty()
        {
            return;
        }
        let paths: HashMap<PathBuf, usize> = self
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.path.clone(), index))
            .collect();
        let (tx, rx) = channel();
        let progress = MetadataProgress::new(self.entries.len());
        self.meta_paths = paths;
        self.meta_rx = Some(rx);
        self.meta_progress = Some(Arc::clone(&progress));
        self.metadata_pending = true;
        self.last_meta_group_build = Some(Instant::now());
        self.status = format!(
            "Indexing metadata 0 / {}",
            format_count(self.entries.len())
        );
        metadata::spawn_metadata_index(
            self.entries.clone(),
            self.meta_cache.clone(),
            progress,
            tx,
        );
        cx.notify();
    }

    /// Whether a worker can still produce results that `poll` needs to pick up.
    fn has_pending_work(&self) -> bool {
        self.scan_rx.is_some()
            || self.metadata_pending
            || self.dupe_progress.is_some()
            || self.remove_pending
            || self.apply_pending
            || self.preview_loading
            || self.thumb_cache.has_pending()
    }

    /// Ask GPUI for a follow-up frame shortly. The task only touches an atomic
    /// flag, never this entity, so it cannot conflict with UI event handlers.
    fn schedule_refresh(&self, cx: &mut Context<Self>) {
        if self.refresh_scheduled.swap(true, Ordering::AcqRel) {
            return;
        }

        let flag = Arc::clone(&self.refresh_scheduled);
        cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(30))
                .await;
            flag.store(false, Ordering::Release);
            let _ = cx.refresh();
        })
        .detach();
    }

    fn rebuild_visible(&mut self) {
        let filter = self.filter.clone();
        self.visible.clear();
        match filter {
            Filter::All => {
                self.visible.extend(0..self.entries.len());
            }
            Filter::Folder(folder) => {
                for (index, entry) in self.entries.iter().enumerate() {
                    if entry.path.starts_with(&folder) {
                        self.visible.push(index);
                    }
                }
            }
        }
        let (key, dir) = (self.gallery_sort, self.gallery_dir);
        sort_visible_entries(&mut self.visible, &self.entries, key, dir);
        self.clear_preview();
        self.scroll_drag = None;
        self.grid_version += 1;
    }

    /// Keep manual overrides aligned with the current entries after a re-scan
    /// or a duplicate removal, matching by path rather than index.
    fn sync_organizer_infos(&mut self) {
        let previous = std::mem::take(&mut self.org_infos);
        let mut by_path: HashMap<PathBuf, MediaInfo> = self
            .entries
            .iter()
            .zip(previous)
            .map(|(entry, info)| (entry.path.clone(), info))
            .collect();
        self.org_infos = self
            .entries
            .iter()
            .map(|entry| {
                by_path
                    .remove(&entry.path)
                    .unwrap_or_else(|| MediaInfo::from_entry(entry))
            })
            .collect();
    }

    fn rebuild_organizer(&mut self) {
        self.org_groups = organizer::build_groups(
            &self.entries,
            &self.org_infos,
            self.org_dimension,
            false,
        );
        self.org_rows.clear();
        let columns = self.org_columns.max(1);
        for (group_index, group) in self.org_groups.iter().enumerate() {
            self.org_rows.push(OrgRow::Header(group_index));
            let rows = (group.indices.len() + columns - 1) / columns;
            for row in 0..rows {
                self.org_rows
                    .push(OrgRow::Images { group: group_index, row });
            }
        }
        self.org_list.reset(self.org_rows.len());
    }

    fn set_org_dimension(&mut self, dimension: Dimension, cx: &mut Context<Self>) {
        if self.org_dimension == dimension {
            return;
        }
        self.org_dimension = dimension;
        self.org_edit = None;
        self.rebuild_organizer();
        cx.notify();
    }

    fn clear_preview(&mut self) {
        self.preview = None;
        self.preview_token = self.preview_token.wrapping_add(1);
        self.preview_image = None;
        self.preview_failed = false;
        self.preview_loading = false;
    }

    fn rebuild_folder_index(&mut self) {
        self.folders_with_children.clear();
        for folder in &self.folders {
            if let Some(parent) = folder.path.parent() {
                self.folders_with_children.insert(parent.to_path_buf());
            }
        }
    }

    fn folder_is_visible(&self, folder: &FolderNode) -> bool {
        let Some(parent) = folder.path.parent() else {
            return false;
        };
        self.expanded.contains(parent)
    }

    fn toggle_expanded(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.expanded.contains(&path) {
            // Collapsing a folder must also collapse everything below it, so a
            // hidden branch cannot reappear on its own later.
            self.expanded.retain(|other| !other.starts_with(&path));
        } else {
            self.expanded.insert(path);
        }
        cx.notify();
    }

    fn reveal_path(&mut self, path: &std::path::Path) {
        let Some(root) = self.root.clone() else {
            return;
        };
        if !path.starts_with(&root) {
            return;
        }
        self.expanded.insert(root.clone());
        let mut current = path.to_path_buf();
        while current != root {
            self.expanded.insert(current.clone());
            match current.parent() {
                Some(parent) if parent.starts_with(&root) => current = parent.to_path_buf(),
                _ => break,
            }
        }
    }

    fn set_root(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.cancel_dupes();
        self.cancel_metadata();
        self.meta_cache.clear();
        self.meta_cache_ready = false;
        self.scan_summary.clear();
        let path = path.canonicalize().unwrap_or(path);
        self.root = Some(path.clone());
        self.entries.clear();
        self.folders.clear();
        self.visible.clear();
        self.folders_with_children.clear();
        self.expanded.clear();
        self.filter = Filter::All;
        self.view = ViewMode::Gallery;
        self.dupe_groups.clear();
        self.dupes_list.reset(0);
        self.org_groups.clear();
        self.org_rows.clear();
        self.org_infos.clear();
        self.org_list.reset(0);
        self.org_selected = None;
        self.org_edit = None;
        self.apply_plan = None;
        self.apply_rx = None;
        self.apply_pending = false;
        self.last_manifest = None;
        self.clear_preview();
        self.generation += 1;
        self.thumb_cache.clear();
        self.scan_files = 0;

        if let Some(db_tx) = &self.db_tx {
            let _ = db_tx.send(DbCommand::LoadMetadata {
                root: path.clone(),
            });
        }
        let (tx, rx) = channel();
        self.scan_rx = Some(rx);
        scan::spawn_scan(path.clone(), tx);
        self.status = format!("Scanning {}…", path.display());
        cx.notify();
    }

    fn cancel_dupes(&mut self) {
        if let Some(progress) = &self.dupe_progress {
            progress.cancel();
        }
        self.dupe_progress = None;
        self.dupe_rx = None;
        self.last_progress = None;
    }

    fn open_folder(&mut self, _: &ClickEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open folder".into()),
        });

        cx.spawn(async move |this, cx| match receiver.await {
            Ok(Ok(Some(paths))) => {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update(cx, |this, cx| this.set_root(path, cx));
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(error)) => {
                let _ = this.update(cx, |this, cx| {
                    this.status = format!("Folder picker failed: {error}");
                    cx.notify();
                });
            }
            Err(_) => {}
        })
        .detach();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(root) = self.root.clone() {
            self.set_root(root, cx);
        }
    }

    fn set_filter(&mut self, filter: Filter, cx: &mut Context<Self>) {
        if let Filter::Folder(path) = &filter {
            self.reveal_path(path);
        }
        self.filter = filter;
        self.rebuild_visible();
        self.grid_scroll = UniformListScrollHandle::new();
        cx.notify();
    }

    fn set_gallery_sort(&mut self, key: GallerySort, cx: &mut Context<Self>) {
        if self.gallery_sort == key {
            return;
        }
        self.gallery_sort = key;
        self.apply_gallery_sort(cx);
    }

    fn toggle_gallery_dir(&mut self, cx: &mut Context<Self>) {
        self.gallery_dir = self.gallery_dir.toggle();
        self.apply_gallery_sort(cx);
    }

    fn apply_gallery_sort(&mut self, cx: &mut Context<Self>) {
        self.rebuild_visible();
        self.grid_scroll = UniformListScrollHandle::new();
        cx.notify();
    }

    fn set_dupe_sort(&mut self, key: DupeSort, cx: &mut Context<Self>) {
        if self.dupe_sort == key {
            return;
        }
        self.dupe_sort = key;
        self.apply_dupe_sort(cx);
    }

    fn toggle_dupe_dir(&mut self, cx: &mut Context<Self>) {
        self.dupe_dir = self.dupe_dir.toggle();
        self.apply_dupe_sort(cx);
    }

    fn apply_dupe_sort(&mut self, cx: &mut Context<Self>) {
        let (key, dir) = (self.dupe_sort, self.dupe_dir);
        sort_dupe_groups(&mut self.dupe_groups, key, dir);
        self.dupes_list.reset(self.dupe_groups.len());
        cx.notify();
    }

    fn find_duplicates(&mut self, cx: &mut Context<Self>) {
        if self.dupe_progress.is_some() {
            self.status = "A duplicate scan is already running.".to_string();
            cx.notify();
            return;
        }
        if self.visible.is_empty() {
            self.status = "No media in the current folder.".to_string();
            cx.notify();
            return;
        }

        let entries: Vec<MediaEntry> = self
            .visible
            .iter()
            .map(|&index| self.entries[index].clone())
            .collect();
        let progress = DupProgress::new();
        let (tx, rx) = channel();
        self.dupe_rx = Some(rx);
        self.dupe_progress = Some(Arc::clone(&progress));
        self.last_progress = Some((PHASE_HASHING, 0, 0));
        self.status = format!(
            "Finding {} duplicates in {} items…",
            self.dupe_mode.label().to_lowercase(),
            format_count(entries.len())
        );
        dupes::spawn_dup_scan(entries, self.dupe_mode, progress, tx);
        cx.notify();
    }

    fn toggle_dupe(&mut self, group: usize, file: usize, cx: &mut Context<Self>) {
        let Some(dupe_group) = self.dupe_groups.get_mut(group) else {
            return;
        };

        let currently_selected = dupe_group
            .files
            .get(file)
            .map(|entry| entry.selected)
            .unwrap_or(false);

        if !currently_selected {
            let remaining = dupe_group
                .files
                .iter()
                .filter(|entry| !entry.selected)
                .count();
            if remaining <= 1 {
                self.status = "Keep at least one file per group.".to_string();
                cx.notify();
                return;
            }
        }

        if let Some(entry) = dupe_group.files.get_mut(file) {
            entry.selected = !currently_selected;
        }
        cx.notify();
    }

    fn select_all_but_first(&mut self, group: usize, cx: &mut Context<Self>) {
        if let Some(dupe_group) = self.dupe_groups.get_mut(group) {
            for (index, file) in dupe_group.files.iter_mut().enumerate() {
                file.selected = index > 0;
            }
        }
        cx.notify();
    }

    fn select_all_duplicates(&mut self, cx: &mut Context<Self>) {
        for group in &mut self.dupe_groups {
            for (index, file) in group.files.iter_mut().enumerate() {
                file.selected = index > 0;
            }
        }
        cx.notify();
    }

    fn clear_selection(&mut self, cx: &mut Context<Self>) {
        for group in &mut self.dupe_groups {
            for file in &mut group.files {
                file.selected = false;
            }
        }
        cx.notify();
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        self.dupe_groups
            .iter()
            .flat_map(|group| group.files.iter())
            .filter(|file| file.selected)
            .map(|file| file.path.clone())
            .collect()
    }

    fn request_removal(&mut self, cx: &mut Context<Self>) {
        if self.selected_paths().is_empty() {
            self.status = "Select at least one duplicate to remove.".to_string();
            cx.notify();
            return;
        }
        self.confirm_remove = true;
        cx.notify();
    }

    fn remove_selected(&mut self, cx: &mut Context<Self>) {
        let paths = self.selected_paths();
        let tx = self.remove_tx.clone();
        self.confirm_remove = false;
        self.status = format!("Moving {} files to Recycle Bin…", paths.len());
        self.remove_pending = true;

        std::thread::spawn(move || {
            let mut moved = Vec::new();
            let mut errors = Vec::new();
            for path in paths {
                match trash::delete(&path) {
                    Ok(()) => moved.push(path),
                    Err(error) => errors.push((path, error.to_string())),
                }
            }
            let _ = tx.send(RemoveEvent::Done { moved, errors });
        });

        cx.notify();
    }

    fn open_preview(&mut self, index: usize, window: &Window, cx: &mut Context<Self>) {
        self.preview = Some(index);
        self.prepare_preview(window);
        cx.notify();
    }

    fn prepare_preview(&mut self, window: &Window) {
        self.preview_token = self.preview_token.wrapping_add(1);
        self.preview_image = None;
        self.preview_failed = false;
        self.preview_loading = false;

        let Some(index) = self.preview else {
            return;
        };
        let Some(&entry_index) = self.visible.get(index) else {
            return;
        };
        let entry = &self.entries[entry_index];
        if entry.kind == MediaKind::Video {
            return;
        }

        self.preview_loading = true;
        spawn_preview_decode(
            PreviewRequest {
                path: entry.path.clone(),
                max: preview_target_size(window),
                token: self.preview_token,
            },
            self.preview_request_tx.clone(),
        );
    }

    fn preview_prev(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(index) = self.preview {
            self.preview = Some(if index == 0 {
                self.visible.len().saturating_sub(1)
            } else {
                index - 1
            });
            self.prepare_preview(window);
            cx.notify();
        }
    }

    fn preview_next(&mut self, window: &Window, cx: &mut Context<Self>) {
        if let Some(index) = self.preview {
            self.preview = Some((index + 1) % self.visible.len().max(1));
            self.prepare_preview(window);
            cx.notify();
        }
    }

    fn close_preview(&mut self, cx: &mut Context<Self>) {
        self.clear_preview();
        cx.notify();
    }

    fn open_video(&mut self, path: PathBuf, name: String, cx: &mut Context<Self>) {
        match shell::open_in_default_app(&path) {
            Ok(()) => {
                self.status = format!("Opening \"{name}\" in the default player.");
            }
            Err(error) => {
                self.status = format!("Could not open \"{name}\": {error}");
            }
        }
        cx.notify();
    }

    fn reveal_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let name = path
            .file_name()
            .unwrap_or_else(|| path.as_os_str())
            .to_string_lossy()
            .into_owned();
        match shell::reveal_in_explorer(&path) {
            Ok(()) => {
                self.status = format!("Opened the folder containing \"{name}\" in File Explorer.");
            }
            Err(error) => {
                self.status = format!("Could not open File Explorer for \"{name}\": {error}");
            }
        }
        cx.notify();
    }

    /// The folder whose direct children should be shown in the content pane's
    /// subfolder row: the root when "All media" is selected, otherwise the
    /// currently filtered folder.
    fn current_folder(&self) -> Option<&std::path::Path> {
        match &self.filter {
            Filter::All => self.root.as_deref(),
            Filter::Folder(path) => Some(path.as_path()),
        }
    }

    /// Direct subfolders of the current folder, derived from the already-scanned
    /// folder list. Each FolderNode carries its own path and recursive count.
    fn direct_subfolders(&self) -> Vec<&FolderNode> {
        let Some(current) = self.current_folder() else {
            return Vec::new();
        };
        self.folders
            .iter()
            .filter(|folder| folder.path.parent() == Some(current))
            .collect()
    }

    /// Build the clickable breadcrumb chain from the scan root down to the
    /// current filter folder. The first crumb always maps back to "All media".
    fn breadcrumb_paths(&self) -> Vec<PathBuf> {
        let Some(root) = &self.root else {
            return Vec::new();
        };
        let mut paths = vec![root.clone()];
        if let Filter::Folder(path) = &self.filter {
            if let Ok(relative) = path.strip_prefix(root) {
                let mut cumulative = root.clone();
                for component in relative.components() {
                    cumulative.push(component.as_os_str());
                    paths.push(cumulative.clone());
                }
            } else {
                paths.push(path.clone());
            }
        }
        paths
    }

    fn compute_columns(&self, viewport_width: f32) -> usize {
        compute_columns(viewport_width)
    }

    /// GPUI 0.2 does not paint scrollbars, so draw a small overlay driven by
    /// the tracked scroll handle. It supports clicking the track to page and
    /// dragging the thumb.
    fn render_scrollbar(
        &mut self,
        id: &'static str,
        target: ScrollTarget,
        kind: ScrollbarKind,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(geometry) = target.geometry() else {
            return div().into_any_element();
        };

        let thumb_target = target.clone();
        let thumb = div()
            .id(SharedString::from(format!("{id}-thumb")))
            .absolute()
            .top(px(geometry.thumb_top - geometry.bounds_top))
            .right(px(1.0))
            .w(px(SCROLLBAR_WIDTH - 4.0))
            .h(px(geometry.thumb_height))
            .rounded_full()
            .bg(rgba(0x8a8a8acc))
            .hover(|style| style.bg(rgba(0xb0b0b0dd)))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    let Some(geometry) = thumb_target.geometry() else {
                        return;
                    };
                    cx.stop_propagation();
                    thumb_target.begin_drag();
                    this.scroll_drag = Some(ScrollDrag {
                        kind,
                        grab: f32::from(event.position.y) - geometry.thumb_top,
                    });
                    cx.notify();
                }),
            );

        let page_target = target.clone();
        let move_target = target.clone();
        let up_target = target.clone();
        let up_out_target = target;

        div()
            .id(id)
            .absolute()
            .top(px(0.0))
            .right(px(0.0))
            .w(px(SCROLLBAR_WIDTH))
            .h_full()
            .bg(rgba(0xffffff10))
            .child(thumb)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, event: &MouseDownEvent, _, cx| {
                    let Some(geometry) = page_target.geometry() else {
                        return;
                    };
                    let y = f32::from(event.position.y);
                    let current = geometry.offset;
                    let next = if y < geometry.thumb_top {
                        current - geometry.viewport
                    } else if y > geometry.thumb_top + geometry.thumb_height {
                        current + geometry.viewport
                    } else {
                        current
                    };
                    page_target.set_offset(next.clamp(0.0, geometry.max_offset));
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                let Some(drag) = this.scroll_drag else {
                    return;
                };
                if drag.kind != kind {
                    return;
                }
                let Some(geometry) = move_target.geometry() else {
                    return;
                };
                let target_top = f32::from(event.position.y) - drag.grab;
                let progress =
                    ((target_top - geometry.bounds_top) / geometry.track).clamp(0.0, 1.0);
                move_target.set_offset(progress * geometry.max_offset);
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseUpEvent, _, cx| {
                    if this.scroll_drag.is_some_and(|drag| drag.kind == kind) {
                        up_target.end_drag();
                        this.scroll_drag = None;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseUpEvent, _, cx| {
                    if this.scroll_drag.is_some_and(|drag| drag.kind == kind) {
                        up_out_target.end_drag();
                        this.scroll_drag = None;
                        cx.notify();
                    }
                }),
            )
            .into_any_element()
    }
}

impl Render for ImageViewer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.poll(cx);

        // The edit field is mounted inside the detail drawer, which may not
        // exist yet when the "Rename"/"Edit" button was clicked. Re-assert
        // focus every frame while an edit is open so keystrokes reach it.
        if self.org_edit.is_some() {
            self.org_focus.focus(window);
        }

        // Keeps polling alive while workers are busy. `render` checks this
        // before the uniform list requests thumbnails, so the processor also
        // calls `schedule_refresh` directly when it queues a new request.
        if self.has_pending_work() {
            self.schedule_refresh(cx);
        }

        let columns = self.compute_columns(f32::from(window.viewport_size().width));
        let mut root = div()
            .flex()
            .flex_row()
            .size_full()
            .bg(rgb(0x181818))
            .text_color(rgb(0xe6e6e6))
            .font_family("Segoe UI")
            .relative()
            .child(self.render_sidebar(cx))
            .child(self.render_main(columns, cx));

        if let Some(index) = self.preview {
            root = root.child(self.render_preview(index, cx));
        }
        if self.confirm_remove {
            root = root.child(self.render_confirm(cx));
        }
        if self.apply_plan.is_some() {
            root = root.child(self.render_apply_modal(cx));
        }
        root
    }
}

impl ImageViewer {
    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let root_path = self
            .root
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| "No folder selected".to_string());

        let root_expanded = self
            .root
            .as_ref()
            .map(|root| self.expanded.contains(root))
            .unwrap_or(false);
        let all_selected = self.filter == Filter::All;

        let root_chevron = if self.folders.is_empty() {
            div().w(px(16.0)).h(px(16.0)).flex_none().into_any_element()
        } else {
            let root_for_toggle = self.root.clone();
            div()
                .id("root-chevron")
                .w(px(16.0))
                .h(px(16.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_xs()
                .text_color(rgb(0x9a9a9a))
                .child(if root_expanded { "▾" } else { "▸" })
                .on_click(cx.listener(
                    move |this, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                        cx.stop_propagation();
                        if let Some(root) = root_for_toggle.clone() {
                            this.toggle_expanded(root, cx);
                        }
                    },
                ))
                .into_any_element()
        };

        let root_row = div()
            .id("all-media")
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .py_1()
            .px_2()
            .rounded_md()
            .cursor_pointer()
            .bg(if all_selected {
                rgb(0x2b5278)
            } else {
                rgba(0x00000000)
            })
            .hover(move |style| {
                style.bg(if all_selected {
                    rgb(0x2b5278)
                } else {
                    rgb(0x2a2a2a)
                })
            })
            .child(root_chevron)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(format!("All media ({})", format_count(self.entries.len()))),
            )
            .on_click(cx.listener(
                |this, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                    this.set_filter(Filter::All, cx);
                },
            ))
            .into_any_element();

        let mut folder_rows: Vec<gpui::AnyElement> = Vec::new();
        for (index, folder) in self.folders.iter().enumerate() {
            if !self.folder_is_visible(folder) {
                continue;
            }

            let selected = self.filter == Filter::Folder(folder.path.clone());
            let has_children = self.folders_with_children.contains(&folder.path);
            let expanded = self.expanded.contains(&folder.path);
            let path = folder.path.clone();
            let path_for_toggle = path.clone();
            let depth = folder.depth;
            let label = format!("{} ({})", folder.label, format_count(folder.count));

            let chevron = if has_children {
                div()
                    .id(("folder-chevron", index))
                    .w(px(16.0))
                    .h(px(16.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .text_xs()
                    .text_color(rgb(0x9a9a9a))
                    .child(if expanded { "▾" } else { "▸" })
                    .on_click(cx.listener(
                        move |this, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                            cx.stop_propagation();
                            this.toggle_expanded(path_for_toggle.clone(), cx);
                        },
                    ))
                    .into_any_element()
            } else {
                div().w(px(16.0)).h(px(16.0)).flex_none().into_any_element()
            };

            folder_rows.push(
                div()
                    .id(("folder-row", index))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .py_1()
                    .pr_2()
                    .pl(px(4.0 + depth as f32 * 12.0))
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if selected {
                        rgb(0x2b5278)
                    } else {
                        rgba(0x00000000)
                    })
                    .hover(move |style| {
                        style.bg(if selected {
                            rgb(0x2b5278)
                        } else {
                            rgb(0x2a2a2a)
                        })
                    })
                    .child(chevron)
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(label))
                    .on_click(cx.listener(
                        move |this, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>| {
                            this.set_filter(Filter::Folder(path.clone()), cx);
                        },
                    ))
                    .into_any_element(),
            );
        }

        let progress = self.render_progress();
        let busy = self.dupe_progress.is_some();
        let status = self.status.clone();

        div()
            .w(px(SIDEBAR_WIDTH))
            .flex_none()
            .h_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(rgb(0x202020))
            .border_r_1()
            .border_color(rgb(0x353535))
            .child(
                div()
                    .flex_none()
                    .p_4()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(div().text_lg().child("Image Viewer"))
                    .child(button(
                        "open-folder",
                        "Open Folder",
                        cx.listener(Self::open_folder),
                    ))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x9a9a9a))
                            .truncate()
                            .child(root_path),
                    )
                    .child(button(
                        "refresh",
                        "Refresh",
                        cx.listener(|this, _, _, cx| this.refresh(cx)),
                    ))
                    .child(div().text_xs().text_color(rgb(0x777777)).child("FOLDERS")),
            )
            .child(
                div()
                    .id("folder-tree")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(root_row)
                    .children(folder_rows),
            )
            .child(
                div()
                    .flex_none()
                    .p_4()
                    .border_t_1()
                    .border_color(rgb(0x353535))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x777777))
                            .child("DUPLICATES"),
                    )
                    .child(div().flex().flex_row().gap_1().children([
                        mode_button(
                            "exact-mode",
                            "Exact",
                            self.dupe_mode == DupeMode::Exact,
                            cx.listener(|this, _, _, cx| {
                                this.dupe_mode = DupeMode::Exact;
                                cx.notify();
                            }),
                        ),
                        mode_button(
                            "similar-mode",
                            "Similar",
                            self.dupe_mode == DupeMode::Similar,
                            cx.listener(|this, _, _, cx| {
                                this.dupe_mode = DupeMode::Similar;
                                cx.notify();
                            }),
                        ),
                    ]))
                    .child(button(
                        "find-dupes",
                        "Find Duplicates",
                        cx.listener(|this, _, _, cx| this.find_duplicates(cx)),
                    ))
                    .child(progress)
                    .child(if busy {
                        button(
                            "cancel-dupes",
                            "Cancel",
                            cx.listener(|this, _, _, cx| {
                                this.cancel_dupes();
                                this.status = "Cancelling duplicate scan…".to_string();
                                cx.notify();
                            }),
                        )
                        .into_any_element()
                    } else {
                        div().into_any_element()
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .p_4()
                    .border_t_1()
                    .border_color(rgb(0x353535))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_xs().text_color(rgb(0x9a9a9a)).child(status))
                    .when(self.metadata_pending, |element| {
                        element.child(
                            div()
                                .id("cancel-metadata")
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(0x8ab4f8))
                                .child("Cancel metadata indexing")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_metadata();
                                    this.status = "Metadata indexing cancelled.".to_string();
                                    cx.notify();
                                })),
                        )
                    }),
            )
    }

    fn render_progress(&self) -> impl IntoElement {
        let Some(progress) = &self.dupe_progress else {
            return div();
        };
        if progress.phase() == PHASE_DONE {
            return div();
        }

        let phase = progress.phase();
        let done = progress.done();
        let total = progress.total();
        let fraction = if total > 0 {
            (done as f64 / total as f64).min(1.0)
        } else {
            0.0
        };

        let label = if phase == PHASE_GROUPING {
            "Grouping results…".to_string()
        } else if self.dupe_mode == DupeMode::Exact {
            format!(
                "Hashing {}/{} · {}",
                format_bytes(done),
                format_bytes(total),
                format_eta_from(done, total, progress)
            )
        } else {
            format!(
                "Decoding {}/{} images · {}",
                done,
                total,
                format_eta_from(done, total, progress)
            )
        };

        div()
            .flex()
            .flex_col()
            .gap_1()
            .child(div().text_xs().text_color(rgb(0x9a9a9a)).child(label))
            .child(
                div()
                    .h(px(4.0))
                    .w_full()
                    .rounded_md()
                    .bg(rgb(0x333333))
                    .child(
                        div()
                            .h_full()
                            .w(px(180.0 * fraction as f32))
                            .rounded_md()
                            .bg(rgb(0x4aa3df)),
                    ),
            )
    }

    /// Clickable breadcrumb chain from the scan root to the current folder.
    /// The first crumb maps back to the "All media" filter.
    fn render_breadcrumb(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let paths = self.breadcrumb_paths();
        if paths.is_empty() {
            return div()
                .text_sm()
                .text_color(rgb(0x9a9a9a))
                .child("No folder selected")
                .into_any_element();
        }

        let mut crumbs: Vec<gpui::AnyElement> = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            if index > 0 {
                crumbs.push(
                    div()
                        .text_color(rgb(0x777777))
                        .child(" › ")
                        .into_any_element(),
                );
            }
            let label = path
                .file_name()
                .unwrap_or_else(|| path.as_os_str())
                .to_string_lossy()
                .into_owned();
            let is_last = index == paths.len() - 1;
            let is_root = index == 0;
            let target = path.clone();
            crumbs.push(
                div()
                    .id(("breadcrumb", index))
                    .cursor_pointer()
                    .text_color(if is_last {
                        rgb(0xe6e6e6)
                    } else {
                        rgb(0x8ab4f8)
                    })
                    .hover(|style| {
                        if is_last {
                            style
                        } else {
                            style.text_color(rgb(0xb3d4fc))
                        }
                    })
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if is_root {
                            this.set_filter(Filter::All, cx);
                        } else {
                            this.set_filter(Filter::Folder(target.clone()), cx);
                        }
                    }))
                    .into_any_element(),
            );
        }

        div()
            .flex()
            .flex_row()
            .items_center()
            .gap_1()
            .min_w_0()
            .children(crumbs)
            .into_any_element()
    }

    /// Pinned horizontal row of the current folder's direct subfolders.
    /// Returns `None` when there are no subfolders to show.
    fn render_subfolder_row(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let subfolders = self.direct_subfolders();
        if subfolders.is_empty() {
            return None;
        }

        let mut tiles: Vec<gpui::AnyElement> = Vec::new();
        for (index, folder) in subfolders.into_iter().enumerate() {
            let path = folder.path.clone();
            let label = folder.label.clone();
            let count = folder.count;
            tiles.push(
                div()
                    .id(("subfolder-tile", index))
                    .flex_none()
                    .w(px(160.0))
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x242424))
                    .hover(|style| style.bg(rgb(0x2f2f2f)))
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_sm().child(label))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x9a9a9a))
                            .child(format!("{} items", format_count(count))),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_filter(Filter::Folder(path.clone()), cx);
                    }))
                    .into_any_element(),
            );
        }

        Some(
            div()
                .id("subfolder-row")
                .flex_none()
                .px_4()
                .py_2()
                .flex()
                .flex_row()
                .gap_2()
                .overflow_x_scroll()
                .children(tiles)
                .into_any_element(),
        )
    }

    fn render_gallery_sort_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex_none()
            .px_4()
            .py_2()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(rgb(0x303030))
            .child(div().text_xs().text_color(rgb(0x777777)).child("SORT"))
            .children([
                mode_button(
                    "gallery-sort-name",
                    GallerySort::Name.label(),
                    self.gallery_sort == GallerySort::Name,
                    cx.listener(|this, _, _, cx| this.set_gallery_sort(GallerySort::Name, cx)),
                ),
                mode_button(
                    "gallery-sort-date",
                    GallerySort::DateModified.label(),
                    self.gallery_sort == GallerySort::DateModified,
                    cx.listener(|this, _, _, cx| {
                        this.set_gallery_sort(GallerySort::DateModified, cx)
                    }),
                ),
                mode_button(
                    "gallery-sort-size",
                    GallerySort::Size.label(),
                    self.gallery_sort == GallerySort::Size,
                    cx.listener(|this, _, _, cx| this.set_gallery_sort(GallerySort::Size, cx)),
                ),
                mode_button(
                    "gallery-sort-type",
                    GallerySort::Type.label(),
                    self.gallery_sort == GallerySort::Type,
                    cx.listener(|this, _, _, cx| this.set_gallery_sort(GallerySort::Type, cx)),
                ),
            ])
            .child(mode_button(
                "gallery-sort-dir",
                self.gallery_dir.glyph(),
                true,
                cx.listener(|this, _, _, cx| this.toggle_gallery_dir(cx)),
            ))
    }

    fn render_dupe_sort_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex_none()
            .px_4()
            .pb_2()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .child(div().text_xs().text_color(rgb(0x777777)).child("SORT"))
            .children([
                mode_button(
                    "dupes-sort-wasted",
                    DupeSort::WastedSpace.label(),
                    self.dupe_sort == DupeSort::WastedSpace,
                    cx.listener(|this, _, _, cx| this.set_dupe_sort(DupeSort::WastedSpace, cx)),
                ),
                mode_button(
                    "dupes-sort-count",
                    DupeSort::GroupSize.label(),
                    self.dupe_sort == DupeSort::GroupSize,
                    cx.listener(|this, _, _, cx| this.set_dupe_sort(DupeSort::GroupSize, cx)),
                ),
                mode_button(
                    "dupes-sort-name",
                    DupeSort::Name.label(),
                    self.dupe_sort == DupeSort::Name,
                    cx.listener(|this, _, _, cx| this.set_dupe_sort(DupeSort::Name, cx)),
                ),
            ])
            .child(mode_button(
                "dupes-sort-dir",
                self.dupe_dir.glyph(),
                true,
                cx.listener(|this, _, _, cx| this.toggle_dupe_dir(cx)),
            ))
    }

    fn render_main(&mut self, columns: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let duplicate_count = self.dupe_groups.len();
        let header = div()
            .h(px(48.0))
            .flex_none()
            .px_4()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .border_b_1()
            .border_color(rgb(0x303030))
            .child(self.render_breadcrumb(cx))
            .child(div().flex_none().flex().flex_row().gap_2().children([
                tab_button(
                    "gallery-tab",
                    "Gallery",
                    self.view == ViewMode::Gallery,
                    cx.listener(|this: &mut ImageViewer, _: &ClickEvent, _, cx| {
                        this.view = ViewMode::Gallery;
                        cx.notify();
                    }),
                ),
                tab_button(
                    "dupes-tab",
                    &format!("Duplicates ({duplicate_count})"),
                    self.view == ViewMode::Duplicates,
                    cx.listener(|this: &mut ImageViewer, _: &ClickEvent, _, cx| {
                        this.view = ViewMode::Duplicates;
                        cx.notify();
                    }),
                ),
                tab_button(
                    "organizer-tab",
                    "Organizer",
                    self.view == ViewMode::Organizer,
                    cx.listener(|this: &mut ImageViewer, _: &ClickEvent, _, cx| {
                        this.view = ViewMode::Organizer;
                        cx.notify();
                    }),
                ),
            ]));

        let body = match self.view {
            ViewMode::Gallery => self.render_gallery(columns, cx).into_any_element(),
            ViewMode::Duplicates => self.render_duplicates(cx).into_any_element(),
            ViewMode::Organizer => self.render_organizer(columns, cx).into_any_element(),
        };

        let mut content = div()
            .flex_1()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(header);

        if self.view == ViewMode::Gallery {
            content = content.child(self.render_gallery_sort_bar(cx));
            if let Some(row) = self.render_subfolder_row(cx) {
                content = content.child(row);
            }
        }

        content.child(body)
    }

    fn render_gallery(&mut self, columns: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.visible.is_empty() {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(rgb(0x9a9a9a))
                .child(if self.scan_rx.is_some() {
                    format!("Scanning… {} files", format_count(self.scan_files))
                } else {
                    "No media in this folder. Open a folder or choose another filter.".to_string()
                })
                .into_any_element();
        }

        let item_count = (self.visible.len() + columns - 1) / columns;
        let gallery_scroll = self.grid_scroll.0.borrow().base_handle.clone();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(
                div().size_full().pr(px(SCROLLBAR_WIDTH)).child(
                    uniform_list(
                        ("gallery-grid", self.grid_version),
            item_count,
            cx.processor(move |this, range: Range<usize>, _window, list_cx| {
                let request_tx = this.thumb_request_tx.clone();
                let generation = this.generation;
                let mut rows = Vec::new();

                for row in range {
                    let mut cells = Vec::new();
                    for column in 0..columns {
                        let index = row * columns + column;
                        if index >= this.visible.len() {
                            cells.push(
                                div()
                                    .w(px(CELL_WIDTH))
                                    .h(px(ROW_HEIGHT))
                                    .flex_none()
                                    .into_any_element(),
                            );
                            continue;
                        }

                        let visible_index = index;
                        let entry_index = this.visible[visible_index];
                        let path = this.entries[entry_index].path.clone();
                        let is_video = this.entries[entry_index].kind == MediaKind::Video;
                        let name = path
                            .file_name()
                            .unwrap_or_else(|| path.as_os_str())
                            .to_string_lossy()
                            .into_owned();

                        if this
                            .thumb_cache
                            .request(path.clone(), generation, &request_tx)
                        {
                            this.schedule_refresh(list_cx);
                        }

                        let thumbnail = match this.thumb_cache.get(&path) {
                            Some(image) => img(image)
                                .id(("thumb-image", visible_index))
                                .object_fit(ObjectFit::Cover)
                                .size_full()
                                .into_any_element(),
                            None if this.thumb_cache.is_failed(&path) => placeholder(
                                if is_video { "No preview" } else { "Unreadable" },
                                THUMB_SIZE,
                            ),
                            None => placeholder("…", THUMB_SIZE),
                        };

                        let mut preview = div()
                            .relative()
                            .w(px(THUMB_SIZE))
                            .h(px(THUMB_SIZE))
                            .flex_none()
                            .overflow_hidden()
                            .rounded_md()
                            .bg(rgb(0x232323))
                            .child(thumbnail);
                        if is_video {
                            preview = preview.child(
                                div()
                                    .absolute()
                                    .bottom(px(6.0))
                                    .right(px(6.0))
                                    .w(px(28.0))
                                    .h(px(28.0))
                                    .rounded_full()
                                    .bg(rgba(0x000000b3))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_color(rgb(0xffffff))
                                    .child("▶"),
                            );
                        }

                        let click_path = path.clone();
                        let click_name = name.clone();
                        cells.push(
                            div()
                                .id(("thumb", visible_index))
                                .w(px(CELL_WIDTH))
                                .h(px(ROW_HEIGHT))
                                .flex_none()
                                .flex()
                                .flex_col()
                                .items_start()
                                .gap_1()
                                .overflow_hidden()
                                .cursor_pointer()
                                .hover(|style| style.bg(rgb(0x242424)))
                                .on_click(list_cx.listener(
                                    move |this, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>| {
                                        if is_video {
                                            this.open_video(click_path.clone(), click_name.clone(), cx);
                                        } else {
                                            this.open_preview(visible_index, window, cx);
                                        }
                                    },
                                ))
                                .child(preview)
                                .child(
                                    div()
                                        .w(px(CELL_WIDTH))
                                        .flex_none()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(rgb(0xcccccc))
                                                .truncate()
                                                .child(name),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_xs()
                                                .text_color(rgb(0x8a8a8a))
                                                .child(file_extension(&path)),
                                        ),
                                )
                                .into_any_element(),
                        );
                    }

                    rows.push(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap_3()
                            .pb_3()
                            .children(cells)
                            .into_any_element(),
                    );
                }

                rows
            }),
                    )
                    .size_full()
                    .track_scroll(self.grid_scroll.clone())
                    .p_4(),
                ),
            )
            .child(self.render_scrollbar(
                "gallery-scrollbar",
                ScrollTarget::Handle(gallery_scroll),
                ScrollbarKind::Gallery,
                cx,
            ))
            .into_any_element()
    }

    fn render_duplicates(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let group_count = self.dupe_groups.len();
        if self.dupes_list.item_count() != group_count {
            self.dupes_list.reset(group_count);
        }

        let selected_count = self
            .dupe_groups
            .iter()
            .flat_map(|group| group.files.iter())
            .filter(|file| file.selected)
            .count();
        let selected_bytes: u64 = self
            .dupe_groups
            .iter()
            .flat_map(|group| group.files.iter())
            .filter(|file| file.selected)
            .map(|file| file.size)
            .sum();

        let header = div()
            .flex_none()
            .px_4()
            .pt_4()
            .pb_2()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_3()
            .child(div().text_sm().child(format!(
                "{} groups · {} selected ({})",
                group_count,
                selected_count,
                format_bytes(selected_bytes)
            )))
            .child(div().flex().flex_row().gap_2().children([
                button(
                    "select-all",
                    "Select all but first",
                    cx.listener(|this, _, _, cx| this.select_all_duplicates(cx)),
                ),
                button(
                    "clear-selection",
                    "Clear selection",
                    cx.listener(|this, _, _, cx| this.clear_selection(cx)),
                ),
                button(
                    "move-to-trash",
                    "Move to Recycle Bin",
                    cx.listener(|this, _, _, cx| this.request_removal(cx)),
                ),
            ]));

        let body = if group_count == 0 {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(rgb(0x9a9a9a))
                .child("No duplicate groups found. Run a scan from the sidebar.")
                .into_any_element()
        } else {
            let list_state = self.dupes_list.clone();
            div()
                .size_full()
                .pr(px(SCROLLBAR_WIDTH))
                .child(
                    list(
                        list_state,
                        cx.processor(move |this, group_index, _window, list_cx| {
                            this.render_dupe_group(group_index, list_cx)
                        }),
                    )
                    .size_full()
                    .p_4(),
                )
                .into_any_element()
        };

        div()
            .id("duplicates-list")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(header)
            .child(self.render_dupe_sort_bar(cx))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .child(body)
                    .child(self.render_scrollbar(
                        "duplicates-scrollbar",
                        ScrollTarget::List(self.dupes_list.clone()),
                        ScrollbarKind::Duplicates,
                        cx,
                    )),
            )
    }

    // ---------------------------------------------------------------- organizer

    fn render_organizer(&mut self, columns: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        if columns != self.org_columns {
            self.org_columns = columns;
            self.rebuild_organizer();
        }

        let group_count = self.org_groups.len();
        let toolbar = div()
            .flex_none()
            .px_4()
            .py_2()
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(rgb(0x303030))
            .child(div().text_xs().text_color(rgb(0x777777)).child("GROUP BY"))
            .children(Dimension::ALL.into_iter().map(|dimension| {
                mode_button(
                    ("org-dimension", dimension as usize),
                    dimension.label(),
                    self.org_dimension == dimension,
                    cx.listener(move |this, _, _, cx| this.set_org_dimension(dimension, cx)),
                )
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_xs()
                    .text_color(rgb(0x8a8a8a))
                    .child(format!("{group_count} group{}", if group_count == 1 { "" } else { "s" })),
            )
            .child(button(
                "organize-apply",
                "Apply to disk",
                cx.listener(|this, _, _, cx| this.request_apply(None, cx)),
            ))
            .child(if self.last_manifest.is_some() {
                button(
                    "organize-undo",
                    "Undo last",
                    cx.listener(|this, _, _, cx| this.undo_apply(cx)),
                )
                .into_any_element()
            } else {
                div().into_any_element()
            });

        let body = if self.org_rows.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(rgb(0x9a9a9a))
                .child(if self.scan_rx.is_some() {
                    format!("Scanning… {} files", format_count(self.scan_files))
                } else {
                    "No media to organize. Open a folder first.".to_string()
                })
                .into_any_element()
        } else {
            let list_state = self.org_list.clone();
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(
                    div().size_full().pr(px(SCROLLBAR_WIDTH)).child(
                        list(
                            list_state,
                            cx.processor(move |this, row_index, _window, list_cx| {
                                this.render_org_row(row_index, columns, list_cx)
                            }),
                        )
                        .size_full()
                        .p_4(),
                    ),
                )
                .child(self.render_scrollbar(
                    "organizer-scrollbar",
                    ScrollTarget::List(self.org_list.clone()),
                    ScrollbarKind::Organizer,
                    cx,
                ))
                .into_any_element()
        };

        let mut root = div()
            .id("organizer")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(toolbar)
            .child(body);
        if self.org_selected.is_some() {
            root = root.child(self.render_org_detail(cx));
        }
        root.into_any_element()
    }

    fn render_org_row(
        &mut self,
        row_index: usize,
        columns: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(row) = self.org_rows.get(row_index).cloned() else {
            return div().into_any_element();
        };
        match row {
            OrgRow::Header(group_index) => self.render_org_header(group_index, cx),
            OrgRow::Images { group, row } => {
                let Some(group) = self.org_groups.get(group).cloned() else {
                    return div().into_any_element();
                };
                let mut cells = Vec::new();
                for column in 0..columns {
                    let position = row * columns + column;
                    let Some(&entry_index) = group.indices.get(position) else {
                        cells.push(
                            div()
                                .w(px(CELL_WIDTH))
                                .h(px(ROW_HEIGHT))
                                .flex_none()
                                .into_any_element(),
                        );
                        continue;
                    };
                    cells.push(self.render_org_cell(entry_index, row_index * columns + column, cx));
                }
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap_3()
                    .pb_3()
                    .children(cells)
                    .into_any_element()
            }
        }
    }

    fn render_org_header(&self, group_index: usize, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(group) = self.org_groups.get(group_index) else {
            return div().into_any_element();
        };
        let label = group.label.clone();
        let detail = group.detail.clone();
        let rename_key = group.key.clone();
        let rename_dimension = self.org_dimension;
        let indices = group.indices.clone();

        div()
            .id(("org-header", group_index))
            .w_full()
            .py_2()
            .px_1()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .border_b_1()
            .border_color(rgb(0x303030))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .child(label),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(div().text_xs().text_color(rgb(0x8a8a8a)).child(detail))
                    .child(button(
                        ("org-group-apply", group_index),
                        "Organize group",
                        cx.listener(move |this, _, _, cx| {
                            this.request_apply(Some(indices.clone()), cx)
                        }),
                    ))
                    .child(button(
                        ("org-group-rename", group_index),
                        "Rename",
                        cx.listener(move |this, _, window, cx| {
                            this.begin_org_edit(OrgEdit::Group {
                                dimension: rename_dimension,
                                key: rename_key.clone(),
                            });
                            this.org_focus.focus(window);
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }

    fn render_org_cell(
        &mut self,
        entry_index: usize,
        position: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some(entry) = self.entries.get(entry_index) else {
            return div().into_any_element();
        };
        let path = entry.path.clone();
        let name = path
            .file_name()
            .unwrap_or_else(|| path.as_os_str())
            .to_string_lossy()
            .into_owned();
        let is_video = entry.kind == MediaKind::Video;
        let generation = self.generation;
        let request_tx = self.thumb_request_tx.clone();

        if self
            .thumb_cache
            .request(path.clone(), generation, &request_tx)
        {
            self.schedule_refresh(cx);
        }

        let thumbnail = match self.thumb_cache.get(&path) {
            Some(image) => img(image)
                .id(("org-thumb-image", position))
                .object_fit(ObjectFit::Cover)
                .size_full()
                .into_any_element(),
            None if self.thumb_cache.is_failed(&path) => {
                placeholder(if is_video { "No preview" } else { "Unreadable" }, THUMB_SIZE)
            }
            None => placeholder("…", THUMB_SIZE),
        };

        let selected = self.org_selected == Some(entry_index);
        div()
            .id(("org-thumb", position))
            .w(px(CELL_WIDTH))
            .h(px(ROW_HEIGHT))
            .flex_none()
            .flex()
            .flex_col()
            .items_start()
            .gap_1()
            .overflow_hidden()
            .cursor_pointer()
            .bg(if selected {
                rgb(0x2b5278)
            } else {
                rgba(0x00000000)
            })
            .hover(|style| {
                style.bg(if selected {
                    rgb(0x2b5278)
                } else {
                    rgb(0x242424)
                })
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.org_selected = Some(entry_index);
                this.org_edit = None;
                cx.notify();
            }))
            .child(
                div()
                    .relative()
                    .w(px(THUMB_SIZE))
                    .h(px(THUMB_SIZE))
                    .flex_none()
                    .overflow_hidden()
                    .rounded_md()
                    .bg(rgb(0x232323))
                    .child(thumbnail)
                    .when(is_video, |element| {
                        element.child(
                            div()
                                .absolute()
                                .bottom(px(6.0))
                                .right(px(6.0))
                                .w(px(28.0))
                                .h(px(28.0))
                                .rounded_full()
                                .bg(rgba(0x000000b3))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_color(rgb(0xffffff))
                                .child("▶"),
                        )
                    }),
            )
            .child(
                div()
                    .w(px(CELL_WIDTH))
                    .flex_none()
                    .text_xs()
                    .text_color(rgb(0xcccccc))
                    .truncate()
                    .child(name),
            )
            .into_any_element()
    }

    fn render_org_detail(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(index) = self.org_selected else {
            return div().into_any_element();
        };
        let Some(entry) = self.entries.get(index) else {
            return div().into_any_element();
        };
        let info = self
            .org_infos
            .get(index)
            .cloned()
            .unwrap_or_else(|| MediaInfo::from_entry(entry));
        let fields = organizer::fields_for(entry, &info);
        let name = entry
            .path
            .file_name()
            .unwrap_or_else(|| entry.path.as_os_str())
            .to_string_lossy()
            .into_owned();
        let path = entry.path.clone();
        let preview_index = self.visible.iter().position(|&visible| visible == index);
        let coordinates = match (entry.lat, entry.lon) {
            (Some(lat), Some(lon)) => format!("GPS {lat:.4}, {lon:.4}"),
            _ => "No GPS in EXIF".to_string(),
        };
        let source = if entry.date_source == "exif" {
            "camera EXIF"
        } else {
            "file date"
        };
        let date = if entry.date_taken > 0 {
            format!("{} ({source})", fields.year)
        } else {
            "Unknown date".to_string()
        };

        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        for dimension in Dimension::ALL {
            let edit = OrgEdit::Photo(dimension);
            let effective = match dimension {
                Dimension::Year => fields.year.clone(),
                Dimension::Event => fields.event.clone(),
                Dimension::Place => fields.place.clone(),
            };
            let overridden = info.overrides.contains_key(&dimension);
            let label = format!("{}: {}", dimension.label(), effective);
            rows.push(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .py_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0xbbbbbb))
                            .truncate()
                            .child(label),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .child(button(
                                ("org-set", dimension as usize),
                                "Edit",
                                cx.listener(move |this, _, window, cx| {
                                    this.begin_org_edit(edit.clone());
                                    this.org_focus.focus(window);
                                    cx.notify();
                                }),
                            ))
                            .when(overridden, |element| {
                                element.child(button(
                                    ("org-clear", dimension as usize),
                                    "Clear",
                                    cx.listener(move |this, _, _, cx| {
                                        this.assign_override(index, dimension, None);
                                        this.rebuild_organizer();
                                        cx.notify();
                                    }),
                                ))
                            }),
                    )
                    .into_any_element(),
            );
        }

        let mut field: Option<gpui::AnyElement> = None;
        if let Some(edit) = &self.org_edit {
            let caption = match edit {
                OrgEdit::Photo(dimension) => format!("New {} for this photo", dimension.label()),
                OrgEdit::Group { .. } => "Rename this group".to_string(),
            };
            let focus = self.org_focus.clone();
            field = Some(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(div().text_xs().text_color(rgb(0x8ab4f8)).child(caption))
                    .child(
                        div()
                            .id("org-edit-field")
                            .track_focus(&focus)
                            .w_full()
                            .min_h(px(28.0))
                            .px_2()
                            .py_1()
                            .rounded_md()
                            .bg(rgb(0x111111))
                            .border_1()
                            .border_color(rgb(0x4aa3df))
                            .text_sm()
                            .child(self.org_edit_text.clone())
                            .on_click(cx.listener(move |_, _, window, _| {
                                focus.focus(window);
                            }))
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                                let modifiers = event.keystroke.modifiers;
                                if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
                                    return;
                                }
                                cx.stop_propagation();
                                let key = event
                                    .keystroke
                                    .key_char
                                    .clone()
                                    .unwrap_or_else(|| event.keystroke.key.clone());
                                match key.as_str() {
                                    "enter" => this.commit_org_edit(cx),
                                    "escape" => {
                                        this.org_edit = None;
                                        this.org_edit_text.clear();
                                        cx.notify();
                                    }
                                    "backspace" => {
                                        this.org_edit_text.pop();
                                        cx.notify();
                                    }
                                    key if key.chars().count() == 1 && !modifiers.shift => {
                                        this.org_edit_text.push_str(key);
                                        cx.notify();
                                    }
                                    key if key.chars().count() == 1 => {
                                        this.org_edit_text.push_str(&key.to_uppercase());
                                        cx.notify();
                                    }
                                    _ => {}
                                }
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .child(button(
                                "org-edit-save",
                                "Save",
                                cx.listener(|this, _, _, cx| this.commit_org_edit(cx)),
                            ))
                            .child(button(
                                "org-edit-cancel",
                                "Cancel",
                                cx.listener(|this, _, _, cx| {
                                    this.org_edit = None;
                                    this.org_edit_text.clear();
                                    cx.notify();
                                }),
                            )),
                    )
                    .into_any_element(),
            );
        }

        div()
            .absolute()
            .top_0()
            .right_0()
            .h_full()
            .w(px(320.0))
            .bg(rgb(0x202020))
            .border_l_1()
            .border_color(rgb(0x3a3a3a))
            .occlude()
            .id("org-detail")
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().text_sm().truncate().child(name))
                    .child(button(
                        "org-detail-close",
                        "Close",
                        cx.listener(|this, _, _, cx| {
                            this.org_selected = None;
                            this.org_edit = None;
                            cx.notify();
                        }),
                    )),
            )
            .child(div().text_xs().text_color(rgb(0x777777)).truncate().child(path.to_string_lossy().into_owned()))
            .child(div().text_xs().text_color(rgb(0x9a9a9a)).child(date))
            .child(div().text_xs().text_color(rgb(0x9a9a9a)).child(coordinates))
            .when_some(field, |element, field| element.child(field))
            .child(div().flex().flex_col().gap_0p5().children(rows))
            .when_some(preview_index, |element, position| {
                element.child(button(
                    "org-detail-preview",
                    "Full preview",
                    cx.listener(move |this, _, window, cx| {
                        this.close_preview(cx);
                        this.open_preview(position, window, cx);
                    }),
                ))
            })
            .into_any_element()
    }

    fn begin_org_edit(&mut self, edit: OrgEdit) {
        self.org_edit_text = match &edit {
            OrgEdit::Photo(dimension) => self
                .org_selected
                .and_then(|index| {
                    let entry = self.entries.get(index)?;
                    let info = self.org_infos.get(index)?;
                    let effective = match dimension {
                        Dimension::Year => organizer::year_label(entry, info),
                        Dimension::Event => organizer::event_label(entry, info),
                        Dimension::Place => organizer::place_label(entry, info),
                    };
                    Some(if info.overrides.contains_key(dimension) {
                        effective
                    } else {
                        String::new()
                    })
                })
                .unwrap_or_default(),
            OrgEdit::Group { key, .. } => {
                if let Some(index) = self
                    .org_groups
                    .iter()
                    .find(|group| group.key == *key)
                    .and_then(|group| group.indices.first().copied())
                {
                    self.org_selected = Some(index);
                }
                key.clone()
            }
        };
        self.org_edit = Some(edit);
    }

    fn assign_override(&mut self, index: usize, dimension: Dimension, value: Option<String>) {
        let Some(entry) = self.entries.get(index) else {
            return;
        };
        if let Some(info) = self.org_infos.get_mut(index) {
            match &value {
                Some(value) => {
                    info.overrides.insert(dimension, value.clone());
                }
                None => {
                    info.overrides.remove(&dimension);
                }
            }
        }
        if let Some(db_tx) = &self.db_tx {
            let _ = db_tx.send(DbCommand::SetAssignment {
                path: entry.path.to_string_lossy().into_owned(),
                dimension: dimension.key().to_string(),
                value,
            });
        }
    }

    fn commit_org_edit(&mut self, cx: &mut Context<Self>) {
        let Some(edit) = self.org_edit.clone() else {
            return;
        };
        let text = self.org_edit_text.trim().to_string();
        let value = if text.is_empty() { None } else { Some(text) };
        match edit {
            OrgEdit::Photo(dimension) => {
                if let Some(index) = self.org_selected {
                    self.assign_override(index, dimension, value);
                }
            }
            OrgEdit::Group { dimension, key } => {
                let indices: Vec<usize> = self
                    .org_groups
                    .iter()
                    .find(|group| group.key == key)
                    .map(|group| group.indices.clone())
                    .unwrap_or_default();
                for index in indices {
                    self.assign_override(index, dimension, value.clone());
                }
            }
        }
        self.org_edit = None;
        self.org_edit_text.clear();
        self.rebuild_organizer();
        cx.notify();
    }

    fn request_apply(&mut self, indices: Option<Vec<usize>>, cx: &mut Context<Self>) {
        if self.entries.is_empty() {
            self.status = "No media to organize.".to_string();
            cx.notify();
            return;
        }
        if self.metadata_pending {
            self.status = "Wait for metadata indexing to finish before organizing.".to_string();
            cx.notify();
            return;
        }
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose destination folder".into()),
        });
        cx.spawn(async move |this, cx| {
            match receiver.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(destination) = paths.into_iter().next() {
                        let _ = this.update(cx, |this, cx| {
                            let selected = indices.unwrap_or_else(|| (0..this.entries.len()).collect());
                            let template = TEMPLATES[this.apply_template.min(TEMPLATES.len() - 1)];
                            let plan = organizer::build_plan(
                                &this.entries,
                                &this.org_infos,
                                &selected,
                                template,
                                &destination,
                                this.apply_mode,
                            );
                            this.apply_indices = selected;
                            this.apply_plan = Some(plan);
                            cx.notify();
                        });
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.status = format!("Folder picker failed: {error}");
                        cx.notify();
                    });
                }
                Err(_) => {}
            }
        })
        .detach();
    }

    fn apply_template(&mut self, index: usize, cx: &mut Context<Self>) {
        self.apply_template = index;
        self.rebuild_apply_plan(cx);
    }

    fn rebuild_apply_plan(&mut self, cx: &mut Context<Self>) {
        let Some(current) = &self.apply_plan else {
            return;
        };
        let destination = current.output_root.clone();
        let template = TEMPLATES[self.apply_template.min(TEMPLATES.len() - 1)];
        let plan = organizer::build_plan(
            &self.entries,
            &self.org_infos,
            &self.apply_indices,
            template,
            &destination,
            self.apply_mode,
        );
        self.apply_plan = Some(plan);
        cx.notify();
    }

    fn confirm_apply(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = self.apply_plan.clone() else {
            return;
        };
        if plan.items.is_empty() {
            self.status = "Nothing to organize with these settings.".to_string();
            cx.notify();
            return;
        }
        let (tx, rx) = channel();
        self.apply_rx = Some(rx);
        self.apply_pending = true;
        self.status = format!("Organizing {} files…", format_count(plan.items.len()));
        organizer::spawn_apply(plan, tx);
        cx.notify();
    }

    fn undo_apply(&mut self, cx: &mut Context<Self>) {
        let Some(manifest) = self.last_manifest.clone() else {
            return;
        };
        let (tx, rx) = channel();
        self.apply_rx = Some(rx);
        self.apply_pending = true;
        self.status = "Undoing last organize…".to_string();
        organizer::spawn_undo(manifest, tx);
        cx.notify();
    }

    fn render_apply_modal(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let Some(plan) = &self.apply_plan else {
            return div().into_any_element();
        };
        let samples: Vec<gpui::AnyElement> = plan
            .items
            .iter()
            .take(12)
            .map(|item| {
                div()
                    .flex()
                    .flex_col()
                    .py_0p5()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x9a9a9a))
                            .truncate()
                            .child(item.source.to_string_lossy().into_owned()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x8ab4f8))
                            .truncate()
                            .child(format!(
                                "{}{}",
                                item.destination.to_string_lossy(),
                                if item.renamed { " · renamed" } else { "" }
                            )),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(0x00000099))
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(620.0))
                    .max_h(px(560.0))
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .overflow_hidden()
                    .rounded_md()
                    .bg(rgb(0x242424))
                    .border_1()
                    .border_color(rgb(0x4a4a4a))
                    .child(div().text_lg().child("Organize files on disk"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(rgb(0xbbbbbb))
                            .child(format!(
                                "{} file{} → {}{}{}",
                                format_count(plan.items.len()),
                                if plan.items.len() == 1 { "" } else { "s" },
                                plan.output_root.to_string_lossy(),
                                if plan.conflicts > 0 {
                                    format!(" · {} renamed to avoid conflicts", plan.conflicts)
                                } else {
                                    String::new()
                                },
                                if plan.skipped > 0 {
                                    format!(" · {} skipped", plan.skipped)
                                } else {
                                    String::new()
                                }
                            )),
                    )
                    .child(div().text_xs().text_color(rgb(0x777777)).child("FOLDER LAYOUT"))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap_1()
                            .children(TEMPLATES.iter().enumerate().map(|(index, template)| {
                                mode_button(
                                    ("org-template", index),
                                    SharedString::from((*template).to_string()),
                                    self.apply_template == index,
                                    cx.listener(move |this, _, _, cx| {
                                        this.apply_template(index, cx)
                                    }),
                                )
                                .into_any_element()
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap_1()
                            .children([
                                mode_button(
                                    "org-mode-copy",
                                    ApplyMode::Copy.label(),
                                    self.apply_mode == ApplyMode::Copy,
                                    cx.listener(|this, _, _, cx| {
                                        this.apply_mode = ApplyMode::Copy;
                                        this.rebuild_apply_plan(cx);
                                    }),
                                )
                                .into_any_element(),
                                mode_button(
                                    "org-mode-move",
                                    ApplyMode::Move.label(),
                                    self.apply_mode == ApplyMode::Move,
                                    cx.listener(|this, _, _, cx| {
                                        this.apply_mode = ApplyMode::Move;
                                        this.rebuild_apply_plan(cx);
                                    }),
                                )
                                .into_any_element(),
                            ]),
                    )
                    .child(
                        div()
                            .id("org-apply-samples")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .rounded_md()
                            .bg(rgb(0x1b1b1b))
                            .p_2()
                            .children(samples),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .justify_end()
                            .gap_2()
                            .child(button(
                                "org-apply-cancel",
                                "Cancel",
                                cx.listener(|this, _, _, cx| {
                                    this.apply_plan = None;
                                    this.apply_pending = false;
                                    cx.notify();
                                }),
                            ))
                            .child(button(
                                "org-apply-confirm",
                                if self.apply_pending {
                                    "Working…"
                                } else {
                                    self.apply_mode.label()
                                },
                                cx.listener(|this, _, _, cx| this.confirm_apply(cx)),
                            )),
                    ),
            )
            .into_any_element()
    }

    fn render_dupe_group(
        &mut self,
        group_index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let request_tx = self.thumb_request_tx.clone();
        let generation = self.generation;
        let mut rows = Vec::new();
        let mut queued = false;

        let (file_count, wasted) = {
            let Some(group) = self.dupe_groups.get(group_index) else {
                return div().into_any_element();
            };
            let wasted: u64 = group
                .files
                .iter()
                .map(|file| file.size)
                .sum::<u64>()
                .saturating_sub(group.files.iter().map(|file| file.size).max().unwrap_or(0));

            for (file_index, file) in group.files.iter().enumerate() {
                let path = file.path.clone();
                let reveal_path = path.clone();
                if self
                    .thumb_cache
                    .request(path.clone(), generation, &request_tx)
                {
                    queued = true;
                }

                let thumbnail = match self.thumb_cache.get(&path) {
                    Some(image) => div()
                        .w(px(48.0))
                        .h(px(48.0))
                        .flex_none()
                        .overflow_hidden()
                        .rounded_md()
                        .child(img(image).object_fit(ObjectFit::Cover).size_full())
                        .into_any_element(),
                    None if self.thumb_cache.is_failed(&path) => div()
                        .w(px(48.0))
                        .h(px(48.0))
                        .flex_none()
                        .overflow_hidden()
                        .child(placeholder("—", 48.0))
                        .into_any_element(),
                    None => div()
                        .w(px(48.0))
                        .h(px(48.0))
                        .flex_none()
                        .overflow_hidden()
                        .child(placeholder("…", 48.0))
                        .into_any_element(),
                };

                rows.push(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(checkbox(
                            file.selected,
                            cx.listener(move |this, _, _, cx| {
                                this.toggle_dupe(group_index, file_index, cx)
                            }),
                            ("check", (group_index as u64) * 100_000 + file_index as u64),
                        ))
                        .child(thumbnail)
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .text_xs()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .child(path.to_string_lossy().into_owned()),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_color(rgb(0x8a8a8a))
                                                .child(file_extension(&path)),
                                        ),
                                )
                                .child(div().text_xs().text_color(rgb(0x9a9a9a)).child(format!(
                                    "{} · {}{}{}",
                                    format_bytes(file.size),
                                    if file.kind == MediaKind::Video {
                                        "video · "
                                    } else {
                                        ""
                                    },
                                    if file_index == 0 { "first" } else { "" },
                                    if file.selected { " · selected" } else { "" }
                                ))),
                        )
                        .child(
                            div()
                                .id((
                                    "reveal-file",
                                    (group_index as u64) * 100_000 + file_index as u64,
                                ))
                                .flex_none()
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(rgb(0x333333))
                                .hover(|style| style.bg(rgb(0x3d3d3d)))
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(0xdddddd))
                                .child("Open folder")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reveal_file(reveal_path.clone(), cx)
                                })),
                        )
                        .into_any_element(),
                );
            }

            (group.files.len(), wasted)
        };

        if queued {
            self.schedule_refresh(cx);
        }

        div()
            .pb_3()
            .child(
                div()
                    .id(("dupe-group", group_index))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x242424))
                    .border_1()
                    .border_color(rgb(0x353535))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(div().text_sm().child(format!(
                                "{} copies · {} reclaimable",
                                file_count,
                                format_bytes(wasted)
                            )))
                            .child(button(
                                ("select-group", group_index),
                                "Select all but first",
                                cx.listener(move |this, _, _, cx| {
                                    this.select_all_but_first(group_index, cx)
                                }),
                            )),
                    )
                    .child(div().flex().flex_col().gap_1().children(rows)),
            )
            .into_any_element()
    }

    fn render_preview(&self, index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(&entry_index) = self.visible.get(index) else {
            return div();
        };
        let entry = &self.entries[entry_index];
        let path = entry.path.clone();
        let is_video = entry.kind == MediaKind::Video;
        let name = path
            .file_name()
            .unwrap_or_else(|| path.as_os_str())
            .to_string_lossy()
            .into_owned();

        let body: gpui::AnyElement = if is_video {
            let open_path = path.clone();
            let open_name = name.clone();
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(0xbbbbbb))
                        .child("Videos open in your default player."),
                )
                .child(button(
                    "preview-open-video",
                    "Open in player",
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.open_video(open_path.clone(), open_name.clone(), cx)
                    }),
                ))
                .into_any_element()
        } else {
            match &self.preview_image {
                Some((token, image)) if *token == self.preview_token => img(image.clone())
                    .id("preview-image")
                    .object_fit(ObjectFit::Contain)
                    .size_full()
                    .into_any_element(),
                _ if self.preview_failed => img(path.clone())
                    .id("preview-image")
                    .object_fit(ObjectFit::Contain)
                    .size_full()
                    .with_fallback(|| {
                        div()
                            .text_sm()
                            .text_color(rgb(0x9a9a9a))
                            .child("Could not load image")
                            .into_any_element()
                    })
                    .into_any_element(),
                _ => div()
                    .text_sm()
                    .text_color(rgb(0x9a9a9a))
                    .child("Loading preview…")
                    .into_any_element(),
            }
        };

        let mut actions: Vec<gpui::AnyElement> = Vec::new();
        if is_video {
            let open_path = path.clone();
            let open_name = name.clone();
            actions.push(
                button(
                    "preview-open",
                    "Open in player",
                    cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.open_video(open_path.clone(), open_name.clone(), cx)
                    }),
                )
                .into_any_element(),
            );
        }
        actions.push(
            button(
                "preview-prev",
                "Previous",
                cx.listener(|this: &mut ImageViewer, _: &ClickEvent, window, cx| {
                    this.preview_prev(window, cx)
                }),
            )
            .into_any_element(),
        );
        actions.push(
            button(
                "preview-next",
                "Next",
                cx.listener(|this: &mut ImageViewer, _: &ClickEvent, window, cx| {
                    this.preview_next(window, cx)
                }),
            )
            .into_any_element(),
        );
        actions.push(
            button(
                "preview-close",
                "Close",
                cx.listener(|this: &mut ImageViewer, _: &ClickEvent, _, cx| this.close_preview(cx)),
            )
            .into_any_element(),
        );

        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(0x000000e6))
            // Block clicks from reaching the tabs, thumbnails and scrollbars
            // behind the overlay. GPUI otherwise dispatches a click to every
            // hitbox under the cursor, so "Next"/"Close" also clicked the
            // Duplicates tab sitting at the same spot in the main header.
            .occlude()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(48.0))
                    .flex_none()
                    .px_4()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().child(format!(
                        "{} · {} · {} / {}",
                        name,
                        if is_video { "video" } else { "image" },
                        index + 1,
                        format_count(self.visible.len())
                    )))
                    .child(div().flex().flex_row().gap_2().children(actions)),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .child(body),
            )
    }

    fn render_confirm(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.selected_paths().len();
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(0x00000099))
            // Keep the confirmation dialog modal: don't let clicks land on the
            // UI behind it while it is open.
            .occlude()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(420.0))
                    .p_5()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .rounded_md()
                    .bg(rgb(0x242424))
                    .border_1()
                    .border_color(rgb(0x4a4a4a))
                    .child(div().text_lg().child("Move duplicates to Recycle Bin?"))
                    .child(
                        div().text_sm().text_color(rgb(0xbbbbbb)).child(format!(
                            "{} selected file{} will be moved to the Windows Recycle Bin. You can restore them later.",
                            count,
                            if count == 1 { "" } else { "s" }
                        )),
                    )
                    .child(
                        div().flex().flex_row().justify_end().gap_2().children([
                            button(
                                "confirm-cancel",
                                "Cancel",
                                cx.listener(|this: &mut ImageViewer, _: &ClickEvent, _, cx| {
                                    this.confirm_remove = false;
                                    cx.notify();
                                }),
                            ),
                            button(
                                "confirm-move",
                                "Move",
                                cx.listener(|this: &mut ImageViewer, _: &ClickEvent, _, cx| {
                                    this.remove_selected(cx)
                                }),
                            ),
                        ]),
                    ),
            )
    }
}

fn placeholder(label: &'static str, size: f32) -> gpui::AnyElement {
    div()
        .w(px(size))
        .h(px(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .bg(rgb(0x2c2c2c))
        .border_1()
        .border_color(rgb(0x353535))
        .text_xs()
        .text_color(rgb(0x777777))
        .child(label)
        .into_any_element()
}

fn file_extension(path: &PathBuf) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| !extension.is_empty())
        .map(|extension| extension.to_ascii_uppercase())
        .unwrap_or_default()
}

fn button(
    id: impl Into<ElementId>,
    label: impl IntoElement,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .py_1()
        .px_3()
        .rounded_md()
        .bg(rgb(0x0e639c))
        .hover(|style| style.bg(rgb(0x1177bb)))
        .cursor_pointer()
        .text_center()
        .text_color(rgb(0xffffff))
        .child(label)
        .on_click(listener)
}

fn mode_button(
    id: impl Into<ElementId>,
    label: impl IntoElement,
    active: bool,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    button(id, label, listener).bg(if active { rgb(0x2f6f9f) } else { rgb(0x333333) })
}

fn tab_button(
    id: impl Into<ElementId>,
    label: &str,
    active: bool,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    button(id, SharedString::from(label.to_string()), listener).bg(if active {
        rgb(0x2f6f9f)
    } else {
        rgb(0x333333)
    })
}

fn checkbox(
    checked: bool,
    listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    id: impl Into<ElementId>,
) -> impl IntoElement {
    div()
        .id(id)
        .w(px(16.0))
        .h(px(16.0))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .border_1()
        .border_color(if checked {
            rgb(0x4aa3df)
        } else {
            rgb(0x777777)
        })
        .bg(if checked {
            rgb(0x0e639c)
        } else {
            rgba(0x00000000)
        })
        .text_color(rgb(0xffffff))
        .text_xs()
        .child(if checked { "✓" } else { "" })
        .cursor_pointer()
        .on_click(listener)
}

fn describe_scan(stats: &scan::ScanStats) -> String {
    let total = stats.images + stats.videos;
    let mut text = format!(
        "{} items · {} images · {} videos",
        format_count(total),
        format_count(stats.images),
        format_count(stats.videos)
    );

    let skipped = stats.skipped_total();
    if skipped > 0 {
        let mut extensions: Vec<_> = stats.skipped.iter().collect();
        extensions.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let list = extensions
            .iter()
            .take(3)
            .map(|(extension, count)| format!("{} {extension}", format_count(**count)))
            .collect::<Vec<_>>()
            .join(", ");
        text.push_str(&format!(
            " · {} other files skipped ({list})",
            format_count(skipped)
        ));
    }

    if stats.errors > 0 {
        text.push_str(&format!(" · {} scan errors", format_count(stats.errors)));
    }

    text.push('.');
    text
}

fn format_count(value: usize) -> String {
    let digits = value.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            formatted.push(',');
        }
        formatted.push(character);
    }
    formatted
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dupes::DupeFile;

    fn entry(path: &str, size: u64, modified: u64) -> MediaEntry {
        MediaEntry {
            path: PathBuf::from(path),
            size,
            modified,
            kind: MediaKind::Image,
            date_taken: 0,
            date_source: "modified",
            lat: None,
            lon: None,
            description: None,
        }
    }

    fn sorted_names(entries: &[MediaEntry], key: GallerySort, dir: SortDir) -> Vec<String> {
        let mut visible: Vec<usize> = (0..entries.len()).collect();
        sort_visible_entries(&mut visible, entries, key, dir);
        visible
            .iter()
            .map(|&index| {
                entries[index]
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    fn dupe_group(paths: &[&str], sizes: &[u64]) -> DupeGroup {
        DupeGroup {
            files: paths
                .iter()
                .zip(sizes)
                .map(|(path, &size)| DupeFile {
                    path: PathBuf::from(path),
                    size,
                    kind: MediaKind::Image,
                    selected: false,
                })
                .collect(),
        }
    }

    fn sorted_group_names(groups: &mut Vec<DupeGroup>, key: DupeSort, dir: SortDir) -> Vec<String> {
        sort_dupe_groups(groups, key, dir);
        groups
            .iter()
            .map(|group| {
                group.files[0]
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn columns_reserve_padding_and_scrollbar() {
        // 1188 - 264 sidebar - 32 padding - 12 scrollbar = 880px of cells.
        // Five 168px cells plus four 12px gaps need 888px, so four fit.
        assert_eq!(compute_columns(1188.0), 4);
        assert_eq!(compute_columns(1368.0), 5);
        assert_eq!(compute_columns(0.0), 1);
    }

    #[test]
    fn gallery_name_sort_is_case_insensitive() {
        let entries = vec![
            entry("b.jpg", 1, 1),
            entry("A.jpg", 1, 1),
            entry("a.jpg", 1, 1),
        ];
        assert_eq!(
            sorted_names(&entries, GallerySort::Name, SortDir::Asc),
            vec!["A.jpg", "a.jpg", "b.jpg"]
        );
        assert_eq!(
            sorted_names(&entries, GallerySort::Name, SortDir::Desc),
            vec!["b.jpg", "a.jpg", "A.jpg"]
        );
    }

    #[test]
    fn gallery_sorts_by_date_size_and_type() {
        let entries = vec![
            entry("first.JPG", 200, 30),
            entry("second.png", 50, 10),
            entry("third.heic", 100, 20),
        ];
        assert_eq!(
            sorted_names(&entries, GallerySort::DateModified, SortDir::Asc),
            vec!["second.png", "third.heic", "first.JPG"]
        );
        assert_eq!(
            sorted_names(&entries, GallerySort::Size, SortDir::Asc),
            vec!["second.png", "third.heic", "first.JPG"]
        );
        assert_eq!(
            sorted_names(&entries, GallerySort::Size, SortDir::Desc),
            vec!["first.JPG", "third.heic", "second.png"]
        );
        assert_eq!(
            sorted_names(&entries, GallerySort::Type, SortDir::Asc),
            vec!["third.heic", "first.JPG", "second.png"]
        );
    }

    #[test]
    fn gallery_sort_leaves_entries_untouched() {
        let entries = vec![entry("b.jpg", 1, 1), entry("a.jpg", 1, 1)];
        let mut visible = vec![0, 1];
        sort_visible_entries(&mut visible, &entries, GallerySort::Name, SortDir::Asc);
        assert_eq!(visible, vec![1, 0]);
        assert_eq!(entries[0].path.file_name().unwrap(), "b.jpg");
        assert_eq!(entries[1].path.file_name().unwrap(), "a.jpg");
    }

    #[test]
    fn dupe_sort_orders_by_wasted_space_group_size_and_name() {
        let mut groups = vec![
            dupe_group(&["a1.jpg", "a2.jpg"], &[100, 100]),
            dupe_group(&["b1.jpg", "b2.jpg"], &[300, 200]),
            dupe_group(&["c1.jpg", "c2.jpg", "c3.jpg"], &[10, 10, 10]),
        ];
        assert_eq!(
            sorted_group_names(&mut groups, DupeSort::WastedSpace, SortDir::Desc),
            vec!["b1.jpg", "a1.jpg", "c1.jpg"]
        );
        assert_eq!(
            sorted_group_names(&mut groups, DupeSort::WastedSpace, SortDir::Asc),
            vec!["c1.jpg", "a1.jpg", "b1.jpg"]
        );
        assert_eq!(
            sorted_group_names(&mut groups, DupeSort::GroupSize, SortDir::Desc),
            vec!["c1.jpg", "b1.jpg", "a1.jpg"]
        );
        assert_eq!(
            sorted_group_names(&mut groups, DupeSort::Name, SortDir::Asc),
            vec!["a1.jpg", "b1.jpg", "c1.jpg"]
        );
        assert_eq!(
            sorted_group_names(&mut groups, DupeSort::Name, SortDir::Desc),
            vec!["c1.jpg", "b1.jpg", "a1.jpg"]
        );
    }
}

fn format_eta_from(done: u64, total: u64, progress: &DupProgress) -> String {
    if progress.phase() == PHASE_GROUPING {
        return "grouping".to_string();
    }
    if done == 0 || total == 0 {
        return "ETA estimating".to_string();
    }
    let elapsed = progress.started.elapsed().as_secs_f64();
    if elapsed <= 0.0 {
        return "ETA estimating".to_string();
    }
    let rate = done as f64 / elapsed;
    if rate <= 0.0 {
        return "ETA estimating".to_string();
    }
    let remaining = total.saturating_sub(done) as f64 / rate;
    let seconds = remaining.ceil().max(0.0) as u64;
    format!("ETA {}:{:02}", seconds / 60, seconds % 60)
}
