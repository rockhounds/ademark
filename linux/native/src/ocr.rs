//! Text recognition with libtesseract, loaded at run time so the build needs no headers. One handle per thread.
use crate::{fail, Res};
use libc::{c_char, c_int, c_void};
use std::ffi::{CStr, CString};

type Handle = *mut c_void;

pub struct Ocr {
    lib: libloading::Library,
    handle: Handle,
}
unsafe impl Send for Ocr {}

/// An image as the X server gives it: 4 bytes a pixel, blue first.
#[derive(Clone)]
pub struct Image {
    pub w: usize,
    pub h: usize,
    pub bgrx: Vec<u8>,
}

/// Screen text is about 14 px high; tesseract wants about 30 px capitals.
const UPSCALE: usize = 3;

impl Ocr {
    pub fn new() -> Res<Ocr> {
        // One thread: the app under test must keep the other cores.
        std::env::set_var("OMP_THREAD_LIMIT", "1");
        let name = std::env::var("ADEMARK_TESSERACT").unwrap_or("libtesseract.so.5".into());
        unsafe {
            let lib = match libloading::Library::new(&name) {
                Ok(l) => l,
                Err(e) => return fail("runtime_error", format!("cannot load {name}: {e}")),
            };
            let create: libloading::Symbol<unsafe extern "C" fn() -> Handle> = lib.get(b"TessBaseAPICreate").unwrap();
            let init: libloading::Symbol<unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int> = lib.get(b"TessBaseAPIInit3").unwrap();
            let set: libloading::Symbol<unsafe extern "C" fn(Handle, *const c_char, *const c_char) -> c_int> = lib.get(b"TessBaseAPISetVariable").unwrap();
            let handle = create();
            let eng = CString::new("eng").unwrap();
            if init(handle, std::ptr::null(), eng.as_ptr()) != 0 {
                return fail("runtime_error", "tesseract has no English data".into());
            }
            // No dictionaries: the original reads without language correction, and the probe is not a word.
            for (k, v) in [("load_system_dawg", "0"), ("load_freq_dawg", "0"), ("debug_file", "/dev/null")] {
                set(handle, CString::new(k).unwrap().as_ptr(), CString::new(v).unwrap().as_ptr());
            }
            drop((create, init, set));
            Ok(Ocr { lib, handle })
        }
    }

    pub fn lines(&self, image: &Image) -> Vec<String> {
        if image.w < 4 || image.h < 4 {
            return vec![];
        }
        let (gray, w, h) = prepare(image);
        unsafe {
            let set_image: libloading::Symbol<unsafe extern "C" fn(Handle, *const u8, c_int, c_int, c_int, c_int)> = self.lib.get(b"TessBaseAPISetImage").unwrap();
            let resolution: libloading::Symbol<unsafe extern "C" fn(Handle, c_int)> = self.lib.get(b"TessBaseAPISetSourceResolution").unwrap();
            let mode: libloading::Symbol<unsafe extern "C" fn(Handle, c_int)> = self.lib.get(b"TessBaseAPISetPageSegMode").unwrap();
            let text: libloading::Symbol<unsafe extern "C" fn(Handle) -> *mut c_char> = self.lib.get(b"TessBaseAPIGetUTF8Text").unwrap();
            let free: libloading::Symbol<unsafe extern "C" fn(*mut c_char)> = self.lib.get(b"TessDeleteText").unwrap();
            // 6: one block of text (a composer). 11: text anywhere (a transcript or a whole window).
            mode(self.handle, if image.h <= 120 { 6 } else { 11 });
            set_image(self.handle, gray.as_ptr(), w as c_int, h as c_int, 1, w as c_int);
            resolution(self.handle, 300);
            let raw = text(self.handle);
            if raw.is_null() {
                return vec![];
            }
            let out = CStr::from_ptr(raw).to_string_lossy().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
            free(raw);
            out
        }
    }
}

/// Gray, dark text on light, enlarged with linear interpolation.
fn prepare(image: &Image) -> (Vec<u8>, usize, usize) {
    let mut gray: Vec<u8> = image.bgrx.chunks_exact(4).map(|p| ((p[2] as u32 * 77 + p[1] as u32 * 150 + p[0] as u32 * 29) >> 8) as u8).collect();
    let mean = gray.iter().map(|v| *v as u64).sum::<u64>() / gray.len().max(1) as u64;
    if mean < 128 {
        gray.iter_mut().for_each(|v| *v = 255 - *v);
    }
    let (w, h) = (image.w * UPSCALE, image.h * UPSCALE);
    let mut out = vec![0u8; w * h];
    for y in 0..h {
        let sy = y as f32 / UPSCALE as f32;
        let (y0, fy) = (sy as usize, sy.fract());
        let y1 = (y0 + 1).min(image.h - 1);
        for x in 0..w {
            let sx = x as f32 / UPSCALE as f32;
            let (x0, fx) = (sx as usize, sx.fract());
            let x1 = (x0 + 1).min(image.w - 1);
            let at = |xx: usize, yy: usize| gray[yy * image.w + xx] as f32;
            let top = at(x0, y0) * (1.0 - fx) + at(x1, y0) * fx;
            let bottom = at(x0, y1) * (1.0 - fx) + at(x1, y1) * fx;
            out[y * w + x] = (top * (1.0 - fy) + bottom * fy) as u8;
        }
    }
    (out, w, h)
}

pub fn read_png(path: &str) -> Res<Image> {
    let not = |_| crate::Failure { code: "bad_arguments", message: format!("not a readable image: {path}"), exit: 2 };
    let file = std::fs::File::open(path).map_err(|e| not(e.to_string()))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().map_err(|e| not(e.to_string()))?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).map_err(|e| not(e.to_string()))?;
    let n = info.color_type.samples();
    let bgrx = buf[..info.buffer_size()].chunks_exact(n).flat_map(|p| if n >= 3 { [p[2], p[1], p[0], 255] } else { [p[0], p[0], p[0], 255] }).collect();
    Ok(Image { w: info.width as usize, h: info.height as usize, bgrx })
}

pub fn write_png(path: &str, image: &Image) -> Res<()> {
    let io = |e: String| crate::Failure { code: "io_error", message: format!("cannot write {path}: {e}"), exit: 4 };
    if let Some(dir) = std::path::Path::new(path).parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::File::create(path).map_err(|e| io(e.to_string()))?;
    let mut e = png::Encoder::new(std::io::BufWriter::new(file), image.w as u32, image.h as u32);
    e.set_color(png::ColorType::Rgb);
    e.set_depth(png::BitDepth::Eight);
    let rgb: Vec<u8> = image.bgrx.chunks_exact(4).flat_map(|p| [p[2], p[1], p[0]]).collect();
    e.write_header().and_then(|mut w| w.write_image_data(&rgb)).map_err(|e| io(e.to_string()))
}

impl Image {
    pub fn crop(&self, r: crate::Rect) -> Image {
        let x0 = (r.x.max(0.0) as usize).min(self.w);
        let y0 = (r.y.max(0.0) as usize).min(self.h);
        let x1 = ((r.x + r.w).max(0.0).ceil() as usize).min(self.w).max(x0);
        let y1 = ((r.y + r.h).max(0.0).ceil() as usize).min(self.h).max(y0);
        let bgrx = (y0..y1).flat_map(|y| self.bgrx[(y * self.w + x0) * 4..(y * self.w + x1) * 4].iter().copied()).collect();
        Image { w: x1 - x0, h: y1 - y0, bgrx }
    }
}
