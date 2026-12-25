//! Windows Quick Look in-process image decoder (replaces Linux fork/landlock jail).
use crate::g2::quick_look_overlay::RasterRefusal;
use gpui::RenderImage;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    First,
    Sharp,
    Vector,
    CompressedVector,
    Heif,
    Picture,
    Prefetch,
    Dxf,
}

impl Mode {
    pub fn host(path: &Path) -> Self {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        use flea::ui_logic_preview_core::pixels::{
            is_compressed_vector, is_dxf_name, is_heif_name, is_vector_name,
        };
        if is_compressed_vector(name) {
            Mode::CompressedVector
        } else if is_vector_name(name) {
            Mode::Vector
        } else if is_dxf_name(name) {
            Mode::Dxf
        } else if is_heif_name(name) {
            Mode::Heif
        } else {
            Mode::Picture
        }
    }
}

pub mod art {
    pub const MAX_FILE_BYTES: u64 = 32 * 1_048_576;
    pub const MAX_HELD_BYTES: u64 = 256 * 1_048_576;
    pub const MAX_EDGE: u32 = 16_384;

    #[derive(Clone, Copy, Debug)]
    pub struct Ask {
        pub scale: f32,
        pub pixels: u32,
        pub vector: bool,
    }
}

pub mod wire {
    pub const MAX_FRAMES: usize = 4096;
}

pub(crate) mod turbo {
    use gpui::RenderImage;
    use std::sync::Arc;
    pub fn warm() -> bool {
        false
    }
    pub fn first(_bytes: &[u8], _target: (u32, u32)) -> Result<Arc<RenderImage>, String> {
        Err("libjpeg-turbo helper unavailable on Windows".into())
    }
}

pub(crate) fn release_rests() {}
pub fn dispatch(_args: &[String]) -> Option<i32> {
    None
}
pub fn use_worker(_executable: PathBuf) {}
pub fn warm() {}
pub(crate) fn warm_calls() -> usize {
    0
}

pub fn picture(
    _file: &File,
    _ask: art::Ask,
) -> Option<crate::g2::doc_preview::markdown::drawn::Drawn> {
    None
}

pub fn decode(
    path: &Path,
    target: (u32, u32),
    _mode: Mode,
    current: &dyn Fn() -> bool,
) -> Result<Arc<RenderImage>, RasterRefusal> {
    if !current() {
        return Err(RasterRefusal::Unreadable);
    }
    let real_path = path
        .to_str()
        .map(flea::bytename::view)
        .unwrap_or(std::borrow::Cow::Borrowed(path));
    let bytes = std::fs::read(real_path.as_ref()).map_err(|_| RasterRefusal::Unreadable)?;
    if bytes.len() > 64 * 1024 * 1024 {
        return Err(RasterRefusal::TooLarge);
    }
    let img = image::load_from_memory(&bytes).map_err(|_| RasterRefusal::Unreadable)?;
    let (tw, th) = (target.0.max(1), target.1.max(1));
    let resized = if img.width() > tw || img.height() > th {
        img.thumbnail(tw, th)
    } else {
        img
    };
    let mut rgba = resized.to_rgba8();
    // GPUI RenderImage expects BGRA pixel order.
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let frame = image::Frame::new(rgba);
    Ok(Arc::new(RenderImage::new(vec![frame])))
}
