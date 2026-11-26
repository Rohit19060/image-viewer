//! Grouping and file-organising logic for the Organizer view.
//!
//! Everything here is pure data work or a background file job; no GPUI types
//! live in this module so the rules can be tested directly.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock, mpsc::Sender},
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

use reverse_geocoder::ReverseGeocoder;

use crate::scan::MediaEntry;

const EVENT_GAP_SECONDS: i64 = 48 * 3_600;
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dimension {
    Year,
    Event,
    Place,
}

impl Dimension {
    pub const ALL: [Dimension; 3] = [Self::Year, Self::Event, Self::Place];

    pub fn label(self) -> &'static str {
        match self {
            Self::Year => "Year",
            Self::Event => "Event",
            Self::Place => "Place",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Year => "year",
            Self::Event => "event",
            Self::Place => "place",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "year" => Some(Self::Year),
            "event" => Some(Self::Event),
            "place" => Some(Self::Place),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct MediaInfo {
    pub overrides: HashMap<Dimension, String>,
}

impl MediaInfo {
    pub fn from_entry(entry: &MediaEntry) -> Self {
        let _ = entry;
        Self::default()
    }
}

#[derive(Clone, Debug)]
pub struct Group {
    /// Stable key used to persist a rename. Renaming sets the same override on
    /// every member, so the key and the displayed label are identical.
    pub key: String,
    pub label: String,
    pub detail: String,
    pub indices: Vec<usize>,
}

#[derive(Clone, Debug)]
pub struct OrganizeFields {
    pub year: String,
    pub event: String,
    pub place: String,
}

pub fn year_label(entry: &MediaEntry, info: &MediaInfo) -> String {
    if let Some(value) = info.overrides.get(&Dimension::Year) {
        return value.clone();
    }
    if entry.date_taken <= 0 {
        return "Unknown year".to_string();
    }
    let days = entry.date_taken.div_euclid(86_400);
    let year = civil_from_days(days).0;
    if year < 1900 || year > 2200 {
        return "Unknown year".to_string();
    }
    year.to_string()
}

/// Inverse of `days_from_civil` in `metadata.rs`; Gregorian calendar only.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += if month <= 2 { 1 } else { 0 };
    (year, month, day)
}

pub fn event_label(entry: &MediaEntry, info: &MediaInfo) -> String {
    if let Some(value) = info.overrides.get(&Dimension::Event) {
        return value.clone();
    }
    if let Some(description) = &entry.description {
        let trimmed = description.trim();
        if !trimmed.is_empty() && trimmed.chars().count() <= 80 {
            return trimmed.to_string();
        }
    }
    folder_hint(entry)
        .map(|hint| format!("{hint} (folder)"))
        .unwrap_or_default()
}

pub fn place_label(entry: &MediaEntry, info: &MediaInfo) -> String {
    if let Some(value) = info.overrides.get(&Dimension::Place) {
        return value.clone();
    }
    if let (Some(lat), Some(lon)) = (entry.lat, entry.lon) {
        return place_from_coordinates(lat, lon);
    }
    folder_hint(entry)
        .map(|hint| format!("{hint} (folder)"))
        .unwrap_or_else(|| "Unknown place".to_string())
}

pub fn fields_for(entry: &MediaEntry, info: &MediaInfo) -> OrganizeFields {
    OrganizeFields {
        year: sanitize_component(&year_label(entry, info)),
        event: sanitize_component(&event_label(entry, info)),
        place: sanitize_component(&place_label(entry, info)),
    }
}

pub fn build_groups(
    entries: &[MediaEntry],
    infos: &[MediaInfo],
    dimension: Dimension,
    descending: bool,
) -> Vec<Group> {
    let mut labels: Vec<String> = match dimension {
        Dimension::Year => entries
            .iter()
            .zip(infos)
            .map(|(entry, info)| year_label(entry, info))
            .collect(),
        Dimension::Event => event_labels(entries, infos),
        Dimension::Place => entries
            .iter()
            .zip(infos)
            .map(|(entry, info)| place_label(entry, info))
            .collect(),
    };
    if labels.len() < entries.len() {
        labels.resize(entries.len(), "Unknown".to_string());
    }

    let mut buckets: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, label) in labels.into_iter().enumerate() {
        let label = if label.trim().is_empty() {
            match dimension {
                Dimension::Year => "Unknown year".to_string(),
                Dimension::Event => "Undated photos".to_string(),
                Dimension::Place => "Unknown place".to_string(),
            }
        } else {
            label
        };
        buckets.entry(label).or_default().push(index);
    }

    let mut groups: Vec<Group> = buckets
        .into_iter()
        .map(|(label, indices)| Group {
            detail: format!("{} item{}", indices.len(), if indices.len() == 1 { "" } else { "s" }),
            key: label.clone(),
            label,
            indices,
        })
        .collect();
    if descending {
        groups.reverse();
    }
    groups
}

/// Event labels: explicit values first, then date clusters. Photos taken
/// within two days of each other become one suggested event.
fn event_labels(entries: &[MediaEntry], infos: &[MediaInfo]) -> Vec<String> {
    let mut labels: Vec<String> = entries
        .iter()
        .zip(infos)
        .map(|(entry, info)| event_label(entry, info))
        .collect();

    let mut dated: Vec<(i64, usize)> = entries
        .iter()
        .enumerate()
        .filter(|(index, entry)| {
            labels[*index].is_empty() && entry.date_taken > 0
        })
        .map(|(index, entry)| (entry.date_taken, index))
        .collect();
    dated.sort_by_key(|&(timestamp, _)| timestamp);

    let mut start = 0usize;
    while start < dated.len() {
        let mut end = start + 1;
        while end < dated.len() && dated[end].0 - dated[end - 1].0 <= EVENT_GAP_SECONDS {
            end += 1;
        }
        let label = date_range_label(dated[start].0, dated[end - 1].0);
        for &(_, index) in &dated[start..end] {
            labels[index] = label.clone();
        }
        start = end;
    }

    for label in &mut labels {
        if label.is_empty() {
            *label = "Undated photos".to_string();
        }
    }
    labels
}

fn date_range_label(first: i64, last: i64) -> String {
    let (year, month, day) = civil_from_days(first.div_euclid(86_400));
    let (last_year, last_month, last_day) = civil_from_days(last.div_euclid(86_400));
    let month_name = MONTHS[(month - 1) as usize];
    if (year, month, day) == (last_year, last_month, last_day) {
        return format!("{month_name} {day}, {year}");
    }
    if year == last_year && month == last_month {
        return format!("{month_name} {day}–{last_day}, {year}");
    }
    if year == last_year {
        return format!(
            "{month_name} {day} – {} {last_day}, {year}",
            MONTHS[(last_month - 1) as usize]
        );
    }
    format!(
        "{month_name} {day}, {year} – {} {last_day}, {last_year}",
        MONTHS[(last_month - 1) as usize]
    )
}

fn folder_hint(entry: &MediaEntry) -> Option<String> {
    let name = entry.path.parent()?.file_name()?.to_string_lossy().into_owned();
    let lower = name.to_ascii_lowercase();
    const GENERIC: &[&str] = &[
        "dcim", "camera", "photos", "pictures", "images", "media", "videos", "image", "photo",
        "album", "gallery", "new folder", "downloads", "desktop",
    ];
    if GENERIC.contains(&lower.as_str())
        || name.chars().all(|character| character.is_ascii_digit())
        || name.chars().count() < 3
        || name.starts_with('.')
    {
        return None;
    }

    let mut hint = name.trim().to_string();
    // Common camera/export prefixes: 2024-07-14 Trip, 20240714_Trip, IMG_2024.
    for separator in ['-', '_', ' '] {
        if let Some((prefix, remainder)) = hint.split_once(separator) {
            if prefix.len() == 4 && prefix.chars().all(|c| c.is_ascii_digit()) {
                hint = remainder.trim_start_matches(separator).to_string();
            } else if prefix.len() == 8 && prefix.chars().all(|c| c.is_ascii_digit()) {
                hint = remainder.trim_start_matches(separator).to_string();
            }
            break;
        }
    }
    if hint.chars().count() < 3 || hint.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some(hint)
}

static GEOCODER: OnceLock<ReverseGeocoder> = OnceLock::new();
static PLACE_CACHE: OnceLock<Mutex<HashMap<(i32, i32), String>>> = OnceLock::new();

fn place_from_coordinates(lat: f64, lon: f64) -> String {
    let cache = PLACE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    // Roughly 5 km buckets: nearby photos share one group and one lookup.
    let key = ((lat * 20.0).round() as i32, (lon * 20.0).round() as i32);
    if let Some(cached) = cache.lock().ok().and_then(|guard| guard.get(&key).cloned()) {
        return cached;
    }
    let geocoder = GEOCODER.get_or_init(ReverseGeocoder::new);
    let nearest = geocoder.search((lat, lon)).record;
    let label = format!("{}, {}", nearest.name, nearest.cc);
    if let Ok(mut guard) = cache.lock() {
        guard.insert(key, label.clone());
    }
    label
}

fn sanitize_component(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => result.push('_'),
            character if character.is_control() => result.push('_'),
            character if character.is_whitespace() => {
                if !result.ends_with(' ') {
                    result.push(' ');
                }
            }
            character => result.push(character),
        }
    }
    let mut result = result.trim().trim_matches('.').to_string();
    if result.is_empty() {
        return "Unknown".to_string();
    }
    result.truncate(80);
    result = result.trim_end().to_string();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&result.to_ascii_uppercase().as_str()) {
        result.insert(0, '_');
    }
    result
}

pub const TEMPLATES: [&str; 5] = [
    "{year}",
    "{year}/{event}",
    "{year}/{place}",
    "{year}/{event}/{place}",
    "{event}/{place}",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyMode {
    Copy,
    Move,
}

impl ApplyMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Copy => "Copy",
            Self::Move => "Move",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApplyItem {
    pub source: PathBuf,
    pub destination: PathBuf,
    pub renamed: bool,
}

#[derive(Clone, Debug)]
pub struct ApplyPlan {
    pub items: Vec<ApplyItem>,
    pub mode: ApplyMode,
    pub output_root: PathBuf,
    pub conflicts: usize,
    pub skipped: usize,
}

/// Build the destination list without touching the filesystem except for
/// checking whether a target already exists.
pub fn build_plan(
    entries: &[MediaEntry],
    infos: &[MediaInfo],
    indices: &[usize],
    template: &str,
    output_root: &Path,
    mode: ApplyMode,
) -> ApplyPlan {
    let mut items = Vec::with_capacity(indices.len());
    let mut conflicts = 0usize;
    let mut skipped = 0usize;
    let mut claimed: HashMap<PathBuf, usize> = HashMap::new();

    for &index in indices {
        let Some(entry) = entries.get(index) else {
            continue;
        };
        let info = infos.get(index).cloned().unwrap_or_default();
        let fields = fields_for(entry, &info);
        let relative = expand_template(template, &fields);
        let Some(file_name) = entry.path.file_name() else {
            skipped += 1;
            continue;
        };
        let mut destination = output_root.join(relative).join(file_name);
        if destination == entry.path || entry.path.starts_with(&destination) {
            skipped += 1;
            continue;
        }
        let mut renamed = false;
        if destination.exists() || claimed.contains_key(&destination) {
            conflicts += 1;
            renamed = true;
            let stem = entry
                .path
                .file_stem()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_else(|| "image".to_string());
            let extension = entry
                .path
                .extension()
                .map(|value| value.to_string_lossy().into_owned());
            let mut attempt = 2usize;
            loop {
                let mut candidate_name = format!("{stem} ({attempt})");
                if let Some(extension) = &extension {
                    candidate_name.push('.');
                    candidate_name.push_str(extension);
                }
                let candidate = destination.with_file_name(candidate_name);
                if !candidate.exists() && !claimed.contains_key(&candidate) {
                    destination = candidate;
                    break;
                }
                attempt += 1;
            }
        }
        claimed.insert(destination.clone(), index);
        items.push(ApplyItem {
            source: entry.path.clone(),
            destination,
            renamed,
        });
    }

    ApplyPlan {
        items,
        mode,
        output_root: output_root.to_path_buf(),
        conflicts,
        skipped,
    }
}

fn expand_template(template: &str, fields: &OrganizeFields) -> PathBuf {
    let mut result = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        result.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            result.push_str(&rest[start..]);
            return PathBuf::from(result);
        };
        let token = &after[..end];
        let value = match token {
            "year" => &fields.year,
            "event" => &fields.event,
            "place" => &fields.place,
            _ => "",
        };
        result.push_str(&sanitize_component(value));
        rest = &after[end + 1..];
    }
    result.push_str(rest);

    let mut path = PathBuf::new();
    for component in result.split(['/', '\\']) {
        let component = component.trim();
        if component.is_empty() || component == "." || component == ".." {
            continue;
        }
        path.push(sanitize_component(component));
    }
    if path.as_os_str().is_empty() {
        path.push("Organized");
    }
    path
}

#[derive(Debug)]
pub enum ApplyEvent {
    Done {
        applied: usize,
        errors: Vec<(PathBuf, String)>,
        manifest: PathBuf,
    },
    Failed(String),
}

pub fn spawn_apply(plan: ApplyPlan, tx: Sender<ApplyEvent>) {
    thread::spawn(move || {
        let mut applied = 0usize;
        let mut errors = Vec::new();
        for item in &plan.items {
            let result = (|| -> std::io::Result<()> {
                if let Some(parent) = item.destination.parent() {
                    fs::create_dir_all(parent)?;
                }
                match plan.mode {
                    ApplyMode::Copy => fs::copy(&item.source, &item.destination).map(|_| ()),
                    ApplyMode::Move => {
                        if fs::rename(&item.source, &item.destination).is_ok() {
                            return Ok(());
                        }
                        fs::copy(&item.source, &item.destination)?;
                        fs::remove_file(&item.source)
                    }
                }
            })();
            match result {
                Ok(()) => applied += 1,
                Err(error) => errors.push((item.source.clone(), error.to_string())),
            }
        }

        let manifest = match write_manifest(&plan) {
            Ok(path) => path,
            Err(error) => {
                let _ = tx.send(ApplyEvent::Failed(error));
                return;
            }
        };
        let _ = tx.send(ApplyEvent::Done {
            applied,
            errors,
            manifest,
        });
    });
}

fn write_manifest(plan: &ApplyPlan) -> Result<PathBuf, String> {
    let directory = plan.output_root.join(".image-viewer");
    fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let path = directory.join(format!("organize-{timestamp}-{}.tsv", std::process::id()));
    let mut contents = format!("# mode={}\n", plan.mode.label().to_ascii_lowercase());
    for item in &plan.items {
        contents.push_str(&item.source.to_string_lossy());
        contents.push('\t');
        contents.push_str(&item.destination.to_string_lossy());
        contents.push('\n');
    }
    fs::write(&path, contents).map_err(|error| error.to_string())?;
    Ok(path)
}

pub fn spawn_undo(manifest: PathBuf, tx: Sender<ApplyEvent>) {
    thread::spawn(move || {
        let contents = match fs::read_to_string(&manifest) {
            Ok(contents) => contents,
            Err(error) => {
                let _ = tx.send(ApplyEvent::Failed(error.to_string()));
                return;
            }
        };
        let mut mode = ApplyMode::Move;
        let mut applied = 0usize;
        let mut errors = Vec::new();
        for line in contents.lines() {
            if let Some(value) = line.strip_prefix("# mode=") {
                mode = if value == "copy" {
                    ApplyMode::Copy
                } else {
                    ApplyMode::Move
                };
                continue;
            }
            let Some((source, destination)) = line.split_once('\t') else {
                continue;
            };
            let source = PathBuf::from(source);
            let destination = PathBuf::from(destination);
            let result: Result<(), String> = (|| match mode {
                ApplyMode::Move => {
                    if let Some(parent) = source.parent() {
                        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                    }
                    fs::rename(&destination, &source).map_err(|error| error.to_string())
                }
                ApplyMode::Copy => fs::remove_file(&destination).map_err(|error| error.to_string()),
            })();
            match result {
                Ok(()) => applied += 1,
                Err(error) => errors.push((destination, error)),
            }
        }
        let _ = tx.send(ApplyEvent::Done {
            applied,
            errors,
            manifest,
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, date: i64) -> MediaEntry {
        MediaEntry {
            path: PathBuf::from(path),
            size: 1,
            modified: 0,
            kind: crate::scan::MediaKind::Image,
            date_taken: date,
            date_source: "exif",
            lat: None,
            lon: None,
            description: None,
        }
    }

    #[test]
    fn civil_dates_round_trip() {
        let days = 1_720_969_445_i64.div_euclid(86_400);
        assert_eq!(civil_from_days(days), (2024, 7, 14));
    }

    #[test]
    fn year_groups_use_exif_and_overrides() {
        let entries = vec![
            entry("a.jpg", 1_704_067_200), // 2024-01-01
            entry("b.jpg", 1_735_689_600), // 2025-01-01
        ];
        let mut infos = vec![MediaInfo::default(), MediaInfo::default()];
        assert_eq!(build_groups(&entries, &infos, Dimension::Year, false).len(), 2);
        infos[1].overrides.insert(Dimension::Year, "2024".into());
        let groups = build_groups(&entries, &infos, Dimension::Year, false);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].indices, vec![0, 1]);
    }

    #[test]
    fn events_cluster_nearby_dates_and_split_long_gaps() {
        let base = 1_720_915_200_i64;
        let entries = vec![
            entry("a.jpg", base),
            entry("b.jpg", base + 3_600),
            entry("c.jpg", base + 10 * 86_400),
        ];
        let infos = vec![MediaInfo::default(); 3];
        let groups = build_groups(&entries, &infos, Dimension::Event, false);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].indices, vec![0, 1]);
        assert_eq!(groups[1].indices, vec![2]);
    }

    #[test]
    fn place_prefers_manual_override_then_unknown() {
        let entry = entry(r"D:\Pictures\one.jpg", 0);
        let mut info = MediaInfo::default();
        assert_eq!(place_label(&entry, &info), "Unknown place");
        info.overrides.insert(Dimension::Place, "Goa".into());
        assert_eq!(place_label(&entry, &info), "Goa");
    }

    #[test]
    fn template_expansion_sanitizes_and_orders_components() {
        let fields = OrganizeFields {
            year: "2024".into(),
            event: "Trip: July".into(),
            place: "Goa/India".into(),
        };
        let path = expand_template("{year}/{event}/{place}", &fields);
        assert_eq!(path, PathBuf::from("2024/Trip_ July/Goa_India"));
    }

    #[test]
    fn plan_renames_conflicting_destinations() {
        let entries = vec![entry("D:/photos/a.jpg", 1), entry("D:/photos/b.jpg", 1)];
        let infos = vec![MediaInfo::default(), MediaInfo::default()];
        let plan = build_plan(
            &entries,
            &infos,
            &[0, 1],
            "{year}",
            Path::new("D:/organized"),
            ApplyMode::Move,
        );
        assert_eq!(plan.items.len(), 2);
        assert_ne!(plan.items[0].destination, plan.items[1].destination);
    }
}
