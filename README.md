# Image Viewer

A fast, native desktop app for browsing a photo and video library, finding duplicate files, and organizing them into folders. Point it at a folder and it indexes everything recursively, showing an instant thumbnail grid while metadata is filled in behind the scenes.

## Features

- **Gallery** — browse all media or filter by folder with a sidebar tree, breadcrumbs, and subfolder tiles. Sort by name, date, size, or type, and open any image in a full-screen preview.
- **Duplicates** — scan with _Exact_ (byte-for-byte) or _Similar_ (perceptual) matching, then select and remove the extras in one click.
- **Organizer** — group photos by **Year**, **Event**, or **Place**, correct the suggested labels, and copy or move the files into a folder structure of your choosing — with a preview of the changes and an undo button.

## Getting started

You need a Rust toolchain that supports edition 2024.

```bash
cargo build --release
cargo test
cargo run --release
```

On the first launch, click **Open Folder** in the sidebar and choose the root of your library. The initial scan and metadata indexing run in the background; the gallery fills in as files are discovered. **Refresh** re-scans the same folder later.

## Using the app

### Browse photos and videos

- Use **All media** or pick a folder in the sidebar to filter the grid. The breadcrumbs above the grid let you jump back up the folder tree.
- Click an image to open the preview overlay; use **Previous**, **Next**, and **Close** to navigate.
- Videos show a ▶ badge. Clicking one opens it in your default player instead of the preview overlay.

### Find and remove duplicates

1. In the sidebar's **DUPLICATES** section, choose **Exact** or **Similar**, then click **Find Duplicates**.
2. Open the **Duplicates** tab and sort groups by wasted space, group size, or name.
3. Tick the copies you want to remove — **Select all but first** is a handy shortcut. Each row also has **Open folder** to locate a file on disk.
4. Click **Move to Recycle Bin** and confirm. Files go to the Recycle Bin, so you can restore them later.

### Organize files into folders

1. Open the **Organizer** tab and choose a grouping: **Year**, **Event**, or **Place**. Labels come from the photos' EXIF data (dates, descriptions, and GPS), falling back to the file date or folder name when that information is missing.
2. Use **Rename** on a group or **Edit** in a photo's detail panel to correct a label. Corrections are remembered for next time.
3. Click **Apply to disk**, choose a destination folder, then pick a folder layout (for example `{year}/{event}/{place}`) and **Copy** or **Move**.
4. Review the sample destinations and confirm. Existing names are renamed automatically to avoid overwriting anything. **Undo last** reverses the most recent operation.

## Contributing

Contributions are welcome. For bugs and larger feature ideas, please open an issue first so the approach can be discussed; for smaller fixes, keep the change focused, run `cargo fmt` and `cargo test`, and include a short description of what you changed and why when you open a pull request.
