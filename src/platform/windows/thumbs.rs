//! Native Windows Shell thumbnail generator (`IShellItemImageFactory::GetImage`) with disk PNG cache.
//! Uses Windows Explorer's native hardware-accelerated thumbnail providers (images, videos, PDFs, Office,
//! fonts, RAW photos) on demand-spawned STA worker threads that sleep with 0% idle CPU via `Condvar`.

use crate::win_backend::{to_wide, win_to_flea, write_line};
use flea::json::escape;
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, Condvar, Mutex,
};
use std::time::Instant;

use windows_sys::core::{GUID, HRESULT};
use windows_sys::Win32::Foundation::SIZE;
use windows_sys::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows_sys::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE,
};
use windows_sys::Win32::UI::Shell::{
    SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_RESIZETOFIT, SIIGBF_THUMBNAILONLY,
};

const THUMB_EDGE: i32 = 256;
const WORKER_COUNT: usize = 3;
const MAX_QUEUED: usize = 192;

// IID_IShellItemImageFactory = {bcc18b79-ba16-442f-80c4-8a59c30c463b}
const IID_ISHELL_ITEM_IMAGE_FACTORY: GUID = GUID {
    data1: 0xbcc1_8b79,
    data2: 0xba16,
    data3: 0x442f,
    data4: [0x80, 0xc4, 0x8a, 0x59, 0xc3, 0x0c, 0x46, 0x3b],
};

#[repr(C)]
struct IShellItemImageFactoryVtbl {
    query_interface: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        *const GUID,
        *mut *mut core::ffi::c_void,
    ) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    release: unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
    get_image: unsafe extern "system" fn(
        *mut core::ffi::c_void,
        SIZE,
        i32,
        *mut HBITMAP,
    ) -> HRESULT,
}

#[repr(C)]
struct IShellItemImageFactory {
    vtbl: *const IShellItemImageFactoryVtbl,
}

#[derive(Clone, Debug)]
pub struct ThumbTag {
    pub token: String,
    pub path: String,
    pub listing: u64,
}

#[derive(Clone)]
pub struct ThumbJob {
    pub generation: u64,
    pub row: usize,
    pub trash_id: Option<usize>,
    pub win_path: PathBuf,
    pub mtime: i64,
    pub size: u64,
    pub cache_only: bool,
    pub refresh: bool,
    pub tag: Option<ThumbTag>,
    pub started: Instant,
}

struct QueueState {
    jobs: VecDeque<ThumbJob>,
    cancelled_rows: HashSet<(u64, usize)>,
    shutdown: bool,
}

pub struct ThumbPool {
    generation: Arc<AtomicU64>,
    state: Arc<(Mutex<QueueState>, Condvar)>,
    spawned: AtomicBool,
    cache_dir: PathBuf,
    writer: Arc<Mutex<io::Stdout>>,
}

impl ThumbPool {
    pub fn new(writer: Arc<Mutex<io::Stdout>>) -> Self {
        let cache_dir = flea::userfile::cache_home()
            .join("flea")
            .join("thumbnails")
            .join("large");
        Self {
            generation: Arc::new(AtomicU64::new(1)),
            state: Arc::new((
                Mutex::new(QueueState {
                    jobs: VecDeque::new(),
                    cancelled_rows: HashSet::new(),
                    shutdown: false,
                }),
                Condvar::new(),
            )),
            spawned: AtomicBool::new(false),
            cache_dir,
            writer,
        }
    }

    pub fn current_gen(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Invalidates all in-flight thumbnail jobs (called on directory change or quit).
    pub fn reset(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut q) = self.state.0.lock() {
            q.jobs.clear();
            q.cancelled_rows.clear();
        }
    }

    pub fn cancel_rows(&self, rows: &[usize]) {
        let g = self.current_gen();
        if let Ok(mut q) = self.state.0.lock() {
            for &r in rows {
                q.cancelled_rows.insert((g, r));
            }
            q.jobs.retain(|j| !(j.generation == g && rows.contains(&j.row)));
        }
    }

    pub fn shutdown(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut q) = self.state.0.lock() {
            q.shutdown = true;
            q.jobs.clear();
            self.state.1.notify_all();
        }
    }

    pub fn is_thumbnailable_name(name: &str) -> bool {
        let ext = Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        matches!(
            ext.as_str(),
            "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "bmp"
                | "ico"
                | "tif"
                | "tiff"
                | "heic"
                | "heif"
                | "avif"
                | "svg"
                | "psd"
                | "qoi"
                | "tga"
                | "hdr"
                | "cr2"
                | "nef"
                | "arw"
                | "dng"
                | "mp4"
                | "mkv"
                | "webm"
                | "mov"
                | "avi"
                | "wmv"
                | "m4v"
                | "pdf"
                | "docx"
                | "xlsx"
                | "pptx"
        )
    }

    /// Checks disk cache synchronously for instant hits (<0.2 ms), otherwise queues onto demand-spawned STA workers.
    pub fn submit(&self, job: ThumbJob) {
        let cache_path = cache_path_for(&self.cache_dir, &job.win_path, job.mtime, job.size);
        if !job.refresh && cache_path.is_file() {
            let flea_file = win_to_flea(&cache_path);
            let ms = job.started.elapsed().as_secs_f64() * 1000.0;
            write_line(&self.writer, &format_job_reply(&job, &flea_file, ms));
            return;
        }
        if job.cache_only {
            let ms = job.started.elapsed().as_secs_f64() * 1000.0;
            write_line(&self.writer, &format_job_reply(&job, "", ms));
            return;
        }
        self.ensure_workers();
        if let Ok(mut q) = self.state.0.lock() {
            q.cancelled_rows.remove(&(job.generation, job.row));
            while q.jobs.len() >= MAX_QUEUED {
                q.jobs.pop_front();
            }
            q.jobs.push_back(job);
            self.state.1.notify_one();
        }
    }

    fn ensure_workers(&self) {
        if self.spawned.swap(true, Ordering::AcqRel) {
            return;
        }
        let _ = fs::create_dir_all(&self.cache_dir);
        for idx in 0..WORKER_COUNT {
            let state = Arc::clone(&self.state);
            let generation = Arc::clone(&self.generation);
            let writer = Arc::clone(&self.writer);
            let cache_dir = self.cache_dir.clone();
            let _ = std::thread::Builder::new()
                .name(format!("flea-win-thumb-{idx}"))
                .spawn(move || worker_loop(state, generation, writer, cache_dir));
        }
    }
}

impl Drop for ThumbPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn cache_path_for(cache_dir: &Path, win_path: &Path, mtime: i64, size: u64) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(win_path.to_string_lossy().as_bytes());
    hasher.update(b"|");
    hasher.update(mtime.to_le_bytes());
    hasher.update(size.to_le_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    cache_dir.join(format!("{hex}.png"))
}

pub fn format_trashthumbed(id: usize, file: &str) -> String {
    format!(r#"{{"t":"trashthumbed","id":{id},"file":"{}"}}"#, escape(file))
}

fn format_job_reply(job: &ThumbJob, file: &str, ms: f64) -> String {
    match job.trash_id {
        Some(id) => format_trashthumbed(id, file),
        None => format_thumbed(job.row, file, ms, job.tag.as_ref()),
    }
}

pub fn format_thumbed(row: usize, file: &str, ms: f64, tag: Option<&ThumbTag>) -> String {
    match tag {
        None => format!(
            r#"{{"t":"thumbed","row":{row},"file":"{}","ms":{ms:.3}}}"#,
            escape(file)
        ),
        Some(t) => format!(
            r#"{{"t":"thumbed","row":{row},"file":"{}","ms":{ms:.3},"thumbToken":"{}","thumbPath":"{}","thumbListing":{}}}"#,
            escape(file),
            escape(&t.token),
            escape(&t.path),
            t.listing
        ),
    }
}

fn worker_loop(
    state: Arc<(Mutex<QueueState>, Condvar)>,
    generation: Arc<AtomicU64>,
    writer: Arc<Mutex<io::Stdout>>,
    cache_dir: PathBuf,
) {
    let hr = unsafe {
        CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    let com_ok = hr >= 0;

    loop {
        let job = {
            let Ok(mut q) = state.0.lock() else { break };
            while q.jobs.is_empty() && !q.shutdown {
                q = match state.1.wait(q) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            if q.shutdown {
                break;
            }
            let Some(job) = q.jobs.pop_front() else {
                continue;
            };
            if job.generation != generation.load(Ordering::Acquire)
                || q.cancelled_rows.contains(&(job.generation, job.row))
            {
                continue;
            }
            job
        };

        let cache_path = cache_path_for(&cache_dir, &job.win_path, job.mtime, job.size);
        let generated = if !job.refresh && cache_path.is_file() {
            true
        } else if com_ok {
            render_shell_thumbnail_to_png(&job.win_path, &cache_path)
        } else {
            false
        };

        if job.generation != generation.load(Ordering::Acquire) {
            continue;
        }
        let cancelled = state
            .0
            .lock()
            .is_ok_and(|q| q.cancelled_rows.contains(&(job.generation, job.row)));
        if cancelled {
            continue;
        }
        let flea_file = if generated {
            win_to_flea(&cache_path)
        } else {
            String::new()
        };
        let ms = job.started.elapsed().as_secs_f64() * 1000.0;
        write_line(&writer, &format_job_reply(&job, &flea_file, ms));
    }

    if com_ok {
        unsafe { CoUninitialize() };
    }
}

/// Renders a file's native Windows Explorer thumbnail via `IShellItemImageFactory::GetImage`
/// and writes a fast-compressed RGBA PNG atomically to `dst_png`.
fn render_shell_thumbnail_to_png(win_path: &Path, dst_png: &Path) -> bool {
    let path_w = to_wide(&win_path.to_string_lossy());
    let mut factory_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let hr = unsafe {
        SHCreateItemFromParsingName(
            path_w.as_ptr(),
            std::ptr::null_mut(),
            &IID_ISHELL_ITEM_IMAGE_FACTORY,
            &mut factory_ptr,
        )
    };
    if hr < 0 || factory_ptr.is_null() {
        return false;
    }

    let mut hbm: HBITMAP = std::ptr::null_mut();
    let flags = SIIGBF_THUMBNAILONLY | SIIGBF_RESIZETOFIT | SIIGBF_BIGGERSIZEOK;
    let get_hr = unsafe {
        let factory = &*(factory_ptr as *const IShellItemImageFactory);
        let vtbl = &*factory.vtbl;
        let res = (vtbl.get_image)(
            factory_ptr,
            SIZE {
                cx: THUMB_EDGE,
                cy: THUMB_EDGE,
            },
            flags,
            &mut hbm,
        );
        (vtbl.release)(factory_ptr);
        res
    };
    if get_hr < 0 || hbm.is_null() {
        return false;
    }

    let ok = extract_hbitmap_to_png(hbm, dst_png);
    unsafe { DeleteObject(hbm as _) };
    ok
}

fn extract_hbitmap_to_png(hbm: HBITMAP, dst_png: &Path) -> bool {
    let mut bmp: BITMAP = unsafe { std::mem::zeroed() };
    let got = unsafe {
        GetObjectW(
            hbm as _,
            std::mem::size_of::<BITMAP>() as i32,
            &mut bmp as *mut _ as *mut _,
        )
    };
    if got == 0 || bmp.bmWidth <= 0 || bmp.bmHeight <= 0 {
        return false;
    }
    let width = bmp.bmWidth as u32;
    let height = bmp.bmHeight as u32;
    if width > 4096 || height > 4096 {
        return false;
    }
    let pixel_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4));
    let Some(pixel_bytes) = pixel_bytes else {
        return false;
    };

    let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bmi.bmiHeader = BITMAPINFOHEADER {
        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: bmp.bmWidth,
        biHeight: -bmp.bmHeight, // top-down DIB
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB,
        biSizeImage: 0,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };

    let mut pixels = vec![0u8; pixel_bytes];
    let hdc = unsafe { GetDC(std::ptr::null_mut()) };
    if hdc.is_null() {
        return false;
    }
    let scanlines = unsafe {
        GetDIBits(
            hdc,
            hbm,
            0,
            height,
            pixels.as_mut_ptr() as *mut _,
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    unsafe { ReleaseDC(std::ptr::null_mut(), hdc) };
    if scanlines <= 0 {
        return false;
    }

    // Convert BGRA -> RGBA. Many GDI/Shell providers leave alpha=0 across opaque bitmaps;
    // detect all-zero alpha and force opaque 255 so thumbnails never render invisible.
    let mut any_alpha = false;
    for px in pixels.chunks_exact_mut(4) {
        px.swap(0, 2);
        if px[3] != 0 {
            any_alpha = true;
        }
    }
    if !any_alpha {
        for px in pixels.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    if let Some(parent) = dst_png.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp_path = dst_png.with_extension(format!("png.tmp.{}", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let file = File::create(&tmp_path)?;
        let mut encoder = png::Encoder::new(BufWriter::new(file), width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&pixels)?;
        Ok(())
    })();

    if write_res.is_ok() {
        if fs::rename(&tmp_path, dst_png).is_ok() {
            return true;
        }
        // If another worker raced and already created dst_png, clean up tmp and treat as success.
        let _ = fs::remove_file(&tmp_path);
        return dst_png.is_file();
    }
    let _ = fs::remove_file(&tmp_path);
    false
}
