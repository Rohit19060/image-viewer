# Image Viewer

- Show image as fast as possible from a folder and sub folders
- Support all image formats and convert them to any format with any size
- In Side bar show the directory selection and selecting will show all the images/content
- Duplicate file detection and removal
- Sort the gallery by name, date, size or type, and duplicate groups by wasted space, group size or name (with ascending/descending toggle)
- Organizer tab: group the library by Year, Event or Place using EXIF dates/GPS (with file-date and folder-name fallbacks); rename a group or edit any photo's year/event/place
- Fast folder walk: EXIF is read afterwards by a cancellable background indexer with bounded header reads (JPEG APP1 only, 1 MB cap for HEIC/RAW); values are cached in SQLite by file fingerprint so Refresh skips unchanged files
- Apply to disk: preview a `{year}/{event}/{place}` layout, choose copy or move, then organize with conflict-safe names and an undo manifest
- SQLite library index at `<folder>/.image-viewer/library.db` (manual tags survive re-scans)
- in Rust and GPUI
