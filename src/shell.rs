//! Platform helpers for media the pure-Rust decoders cannot read directly.
//!
//! Videos are decoded by the Windows Shell thumbnail provider and opened with
//! the user's default player. On other platforms these functions report an
//! error instead of failing to compile.

#[cfg(not(windows))]
mod imp {
    use std::path::Path;

    use image::RgbaImage;

    pub fn video_thumbnail(_path: &Path, _size: u32) -> Result<RgbaImage, String> {
        Err("video thumbnails are only available on Windows".to_string())
    }

    pub fn open_in_default_app(_path: &Path) -> Result<(), String> {
        Err("opening videos externally is only supported on Windows".to_string())
    }

    pub fn reveal_in_explorer(_path: &Path) -> Result<(), String> {
        Err("revealing files in Explorer is only supported on Windows".to_string())
    }
}

#[cfg(windows)]
mod imp {
    use std::{ffi::c_void, mem::size_of, path::Path};

    use image::RgbaImage;
    use windows::{
        Win32::{
            Foundation::{RPC_E_CHANGED_MODE, SIZE},
            Graphics::Gdi::{
                BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC,
                DeleteObject, GetDC, GetDIBits, GetObjectW, HBITMAP, HGDIOBJ, ReleaseDC,
                SelectObject,
            },
            System::Com::{COINIT_MULTITHREADED, CoInitializeEx},
            UI::{
                Shell::{
                    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_THUMBNAILONLY,
                    ShellExecuteW,
                },
                WindowsAndMessaging::SW_SHOWNORMAL,
            },
        },
        core::PCWSTR,
    };

    thread_local! {
        static COM_READY: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }

    /// Shell APIs reject the `\\?\` prefix that `canonicalize` adds on
    /// Windows, so give them the classic path form instead.
    fn readable_path(path: &Path) -> String {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            match rest.strip_prefix("UNC\\") {
                Some(unc) => format!(r"\\{unc}"),
                None => rest.to_string(),
            }
        } else {
            text.into_owned()
        }
    }

    fn wide(path: &Path) -> Vec<u16> {
        readable_path(path).encode_utf16().chain(Some(0)).collect()
    }

    fn ensure_com() -> Result<(), String> {
        COM_READY.with(|ready| {
            if ready.get().is_none() {
                // SAFETY: initialising COM on this worker thread; the process
                // keeps it alive for the lifetime of the thread.
                let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let ok = result.is_ok() || result == RPC_E_CHANGED_MODE;
                ready.set(Some(ok));
            }
            match ready.get() {
                Some(true) => Ok(()),
                _ => Err("COM could not be initialised".to_string()),
            }
        })
    }

    unsafe fn hbitmap_to_rgba(hbitmap: HBITMAP) -> Result<RgbaImage, String> {
        let mut bitmap = BITMAP::default();
        // SAFETY: `bitmap` is a valid BITMAP output buffer.
        let copied = unsafe {
            GetObjectW(
                HGDIOBJ::from(hbitmap),
                size_of::<BITMAP>() as i32,
                Some(&mut bitmap as *mut _ as *mut c_void),
            )
        };
        if copied == 0 || bitmap.bmWidth <= 0 || bitmap.bmHeight <= 0 {
            unsafe {
                let _ = DeleteObject(HGDIOBJ::from(hbitmap));
            }
            return Err("the shell returned an invalid bitmap".to_string());
        }

        let width = bitmap.bmWidth as u32;
        let height = bitmap.bmHeight.unsigned_abs();
        let mut info = BITMAPINFO::default();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            // Negative height requests a top-down buffer.
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0,
            ..Default::default()
        };

        let mut buffer = vec![0u8; width as usize * height as usize * 4];
        // SAFETY: the bitmap and dimensions were obtained from GDI above, and
        // the destination buffer is large enough for a 32-bit top-down DIB.
        let lines = unsafe {
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let previous = SelectObject(memory, HGDIOBJ::from(hbitmap));
            let lines = GetDIBits(
                memory,
                hbitmap,
                0,
                height,
                Some(buffer.as_mut_ptr() as *mut c_void),
                &mut info,
                DIB_RGB_COLORS,
            );
            SelectObject(memory, previous);
            let _ = DeleteDC(memory);
            let _ = ReleaseDC(None, screen);
            lines
        };
        // SAFETY: the bitmap is owned by this function.
        unsafe {
            let _ = DeleteObject(HGDIOBJ::from(hbitmap));
        }

        if lines == 0 {
            return Err("the shell thumbnail could not be read".to_string());
        }

        // Shell thumbnails are BGRA. Video frames are opaque, so force alpha
        // to opaque even when the provider leaves the alpha channel zeroed.
        for pixel in buffer.chunks_exact_mut(4) {
            pixel.swap(0, 2);
            pixel[3] = 255;
        }

        RgbaImage::from_raw(width, height, buffer)
            .ok_or_else(|| "the shell returned an malformed bitmap".to_string())
    }

    pub fn video_thumbnail(path: &Path, size: u32) -> Result<RgbaImage, String> {
        ensure_com()?;
        let path = wide(path);
        let size = size.clamp(16, 1024);

        // SAFETY: COM is initialised on this thread and `path` is a valid
        // null-terminated UTF-16 string.
        let factory: IShellItemImageFactory = unsafe {
            SHCreateItemFromParsingName(
                PCWSTR(path.as_ptr()),
                None::<&windows::Win32::System::Com::IBindCtx>,
            )
            .map_err(|error| format!("the shell could not read the video: {error}"))?
        };

        // SAFETY: `factory` is a live shell item.
        let hbitmap = unsafe {
            factory
                .GetImage(
                    SIZE {
                        cx: size as i32,
                        cy: size as i32,
                    },
                    SIIGBF_THUMBNAILONLY,
                )
                .map_err(|error| format!("no video thumbnail available: {error}"))?
        };

        // SAFETY: `hbitmap` is a bitmap returned by the shell and is consumed
        // by `hbitmap_to_rgba`.
        unsafe { hbitmap_to_rgba(hbitmap) }
    }

    pub fn open_in_default_app(path: &Path) -> Result<(), String> {
        let path = wide(path);
        let operation: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();

        // SAFETY: both strings are valid and null-terminated.
        let result = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(operation.as_ptr()),
                PCWSTR(path.as_ptr()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };

        // ShellExecuteW returns a value greater than 32 on success.
        if result.0 as usize > 32 {
            Ok(())
        } else {
            Err(format!(
                "the default application could not be opened (code {})",
                result.0 as usize
            ))
        }
    }

    /// Open the file's containing folder in File Explorer and select the file.
    pub fn reveal_in_explorer(path: &Path) -> Result<(), String> {
        let operation: Vec<u16> = "open".encode_utf16().chain(Some(0)).collect();
        let explorer: Vec<u16> = "explorer.exe".encode_utf16().chain(Some(0)).collect();
        let parameters: Vec<u16> = format!("/select,\"{}\"", readable_path(path))
            .encode_utf16()
            .chain(Some(0))
            .collect();

        // SAFETY: all three strings are valid and null-terminated.
        let result = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(operation.as_ptr()),
                PCWSTR(explorer.as_ptr()),
                PCWSTR(parameters.as_ptr()),
                None,
                SW_SHOWNORMAL,
            )
        };

        if result.0 as usize > 32 {
            Ok(())
        } else {
            Err(format!(
                "File Explorer could not be opened (code {})",
                result.0 as usize
            ))
        }
    }
}

pub use imp::{open_in_default_app, reveal_in_explorer, video_thumbnail};
