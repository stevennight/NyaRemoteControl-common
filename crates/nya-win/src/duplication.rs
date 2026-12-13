//! DXGI Desktop Duplication wrapper. Must be created on the adapter that
//! drives the output (design doc §3.5) and on a thread attached to the
//! current input desktop (see [`crate::desktop`]).

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT};
use windows::Win32::Graphics::Dxgi::{
    IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_DESC, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_POINTER_SHAPE_INFO,
};

use crate::d3d::D3dDevice;

#[derive(Debug, thiserror::Error)]
pub enum DupError {
    /// Desktop switch, mode change, fullscreen transition: recreate the duplicator.
    #[error("desktop duplication access lost")]
    AccessLost,
    /// Driver reset / GPU removed (e.g. MUX switch): rebuild devices and topology.
    #[error("GPU device removed or reset")]
    DeviceLost,
    #[error("{0}")]
    Other(#[from] windows::core::Error),
}

fn classify(e: windows::core::Error) -> DupError {
    let c = e.code();
    if c == DXGI_ERROR_ACCESS_LOST || c == DXGI_ERROR_INVALID_CALL {
        DupError::AccessLost
    } else if c == DXGI_ERROR_DEVICE_REMOVED || c == DXGI_ERROR_DEVICE_RESET {
        DupError::DeviceLost
    } else {
        DupError::Other(e)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u32,
    pub height: u32,
    pub hot_x: i32,
    pub hot_y: i32,
    /// DXGI pointer shape type (1 monochrome, 2 color, 4 masked color), for logs.
    pub kind: u32,
    /// Straight-alpha RGBA.
    pub rgba: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct PointerUpdate {
    /// (x, y, visible) of the top-left of the cursor image in output pixels.
    pub position: Option<(i32, i32, bool)>,
    pub shape: Option<CursorShape>,
}

pub struct Frame {
    /// New desktop image; only valid until [`Duplicator::release`].
    pub image: Option<ID3D11Texture2D>,
    pub pointer: PointerUpdate,
    pub accumulated_frames: u32,
}

pub struct Duplicator {
    dup: IDXGIOutputDuplication,
    pub width: u32,
    pub height: u32,
    /// DXGI_MODE_ROTATION (1 = identity).
    pub rotation: i32,
    holding: bool,
    shape_buf: Vec<u8>,
    /// No image delivered yet. The first acquired resource always holds the
    /// full desktop, but a static screen (e.g. the logon screen) may report
    /// `LastPresentTime == 0` for it, and nothing else would ever arrive.
    first: bool,
}

impl Duplicator {
    pub fn new(dev: &D3dDevice, output: &IDXGIOutput) -> Result<Self, DupError> {
        Self::create(dev, output, false)
    }

    /// Only the legacy `DuplicateOutput` (no `DuplicateOutput1`).
    pub fn new_legacy(dev: &D3dDevice, output: &IDXGIOutput) -> Result<Self, DupError> {
        Self::create(dev, output, true)
    }

    fn create(dev: &D3dDevice, output: &IDXGIOutput, legacy: bool) -> Result<Self, DupError> {
        if legacy {
            let dup = unsafe { output.cast::<IDXGIOutput1>()?.DuplicateOutput(&dev.device).map_err(classify)? };
            return Ok(Self::wrap(dup));
        }
        let dup = unsafe {
            // On an HDR desktop ask for the FP16 scRGB image and tone-map it
            // ourselves: the 8-bit image DXGI produces there is washed out /
            // overexposed. Otherwise 8-bit BGRA (also for 10-bit SDR desktops).
            let formats: &[DXGI_FORMAT] = if crate::topology::is_hdr(output) {
                &[DXGI_FORMAT_R16G16B16A16_FLOAT]
            } else {
                &[DXGI_FORMAT_B8G8R8A8_UNORM]
            };
            match output.cast::<IDXGIOutput5>() {
                Ok(o5) => match o5.DuplicateOutput1(&dev.device, 0, formats) {
                    Ok(d) => d,
                    Err(_) => output.cast::<IDXGIOutput1>()?.DuplicateOutput(&dev.device).map_err(classify)?,
                },
                Err(_) => output.cast::<IDXGIOutput1>()?.DuplicateOutput(&dev.device).map_err(classify)?,
            }
        };
        Ok(Self::wrap(dup))
    }

    fn wrap(dup: IDXGIOutputDuplication) -> Self {
        let desc: DXGI_OUTDUPL_DESC = unsafe { dup.GetDesc() };
        Self {
            dup,
            width: desc.ModeDesc.Width,
            height: desc.ModeDesc.Height,
            rotation: desc.Rotation.0,
            holding: false,
            shape_buf: Vec::new(),
            first: true,
        }
    }

    /// Use only presented images, also for the first one. For a duplication
    /// re-created after access was lost while the caller still has the
    /// desktop's picture: its unpresented first image is no news, and on some
    /// HDR displays that keep losing access it comes up black.
    pub fn skip_unpresented_first(&mut self) {
        self.first = false;
    }

    /// Wait up to `timeout_ms` for a new frame or pointer update.
    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<Frame>, DupError> {
        self.release();
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        match unsafe { self.dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) => return Err(classify(e)),
        }
        self.holding = true;

        let image = if info.LastPresentTime != 0 || self.first {
            res.and_then(|r| r.cast::<ID3D11Texture2D>().ok())
        } else {
            None
        };
        if image.is_some() {
            self.first = false;
        }
        let mut pointer = PointerUpdate::default();
        if info.LastMouseUpdateTime != 0 {
            let p = info.PointerPosition;
            pointer.position = Some((p.Position.x, p.Position.y, p.Visible.as_bool()));
        }
        if info.PointerShapeBufferSize > 0 {
            pointer.shape = self.pointer_shape(info.PointerShapeBufferSize).ok().flatten();
        }
        Ok(Some(Frame { image, pointer, accumulated_frames: info.AccumulatedFrames }))
    }

    /// Release the frame acquired last. Call right after copying the image.
    pub fn release(&mut self) {
        if self.holding {
            unsafe {
                let _ = self.dup.ReleaseFrame();
            }
            self.holding = false;
        }
    }

    fn pointer_shape(&mut self, size: u32) -> windows::core::Result<Option<CursorShape>> {
        self.shape_buf.resize(size as usize, 0);
        let mut required = 0u32;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        unsafe {
            self.dup.GetFramePointerShape(
                size,
                self.shape_buf.as_mut_ptr() as *mut _,
                &mut required,
                &mut info,
            )?;
        }
        Ok(convert_pointer_shape(&info, &self.shape_buf))
    }
}

impl Drop for Duplicator {
    fn drop(&mut self) {
        self.release();
    }
}

const SHAPE_MONOCHROME: u32 = 1;
const SHAPE_COLOR: u32 = 2;
const SHAPE_MASKED_COLOR: u32 = 4;

/// Convert a DXGI pointer shape to straight RGBA.
///
/// Thin XOR ("invert screen") strokes such as the text I-beam are drawn black
/// with a white halo so they stay visible on dark backgrounds. Filled XOR
/// shapes (such as legacy/Chromium grabbing-hand or Windows Inverted cursors,
/// or XOR interiors enclosed by an opaque dark outline) keep their XOR RGB fill
/// (white in monochrome) with a black outline halo so the interior does not
/// collapse into an inverted black blotch.
pub fn convert_pointer_shape(info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, buf: &[u8]) -> Option<CursorShape> {
    let pitch = info.Pitch as usize;
    let (w, h) = match info.Type {
        SHAPE_MONOCHROME => (info.Width, info.Height / 2),
        _ => (info.Width, info.Height),
    };
    if w == 0 || h == 0 {
        return None;
    }
    let (wu, hu) = (w as usize, h as usize);
    let mut rgba = vec![0u8; wu * hu * 4];
    let mut invert: Vec<Option<[u8; 3]>> = vec![None; wu * hu];
    for y in 0..hu {
        for x in 0..wu {
            let idx = y * wu + x;
            let o = idx * 4;
            let px: [u8; 4] = match info.Type {
                SHAPE_MONOCHROME => {
                    let bit = 0x80u8 >> (x % 8);
                    let and = buf.get(y * pitch + x / 8)? & bit != 0;
                    let xor = buf.get((y + hu) * pitch + x / 8)? & bit != 0;
                    match (and, xor) {
                        (false, false) => [0, 0, 0, 255],
                        (false, true) => [255, 255, 255, 255],
                        (true, false) => [0, 0, 0, 0],
                        (true, true) => {
                            invert[idx] = Some([255, 255, 255]);
                            [0, 0, 0, 255]
                        }
                    }
                }
                SHAPE_COLOR => {
                    let s = buf.get(y * pitch + x * 4..y * pitch + x * 4 + 4)?;
                    [s[2], s[1], s[0], s[3]]
                }
                SHAPE_MASKED_COLOR => {
                    let s = buf.get(y * pitch + x * 4..y * pitch + x * 4 + 4)?;
                    if s[3] == 0 {
                        [s[2], s[1], s[0], 255]
                    } else if s[3] < 0xFF {
                        // DPI-scaled / anti-aliased mask transition between 0 (opaque)
                        // and 0xFF (masked): convert to smooth straight-alpha RGBA
                        // instead of misclassifying edge pixels as XOR-invert black.
                        let a = 255 - s[3];
                        let (mut r, mut g, mut b) = (s[2], s[1], s[0]);
                        if r.max(g).max(b) <= a && a > 0 {
                            r = ((r as u16 * 255 + (a as u16 / 2)) / a as u16).min(255) as u8;
                            g = ((g as u16 * 255 + (a as u16 / 2)) / a as u16).min(255) as u8;
                            b = ((b as u16 * 255 + (a as u16 / 2)) / a as u16).min(255) as u8;
                        }
                        [r, g, b, a]
                    } else if s[0] == 0 && s[1] == 0 && s[2] == 0 {
                        [0, 0, 0, 0]
                    } else {
                        invert[idx] = Some([s[2], s[1], s[0]]);
                        [0, 0, 0, 255]
                    }
                }
                _ => return None,
            };
            rgba[o..o + 4].copy_from_slice(&px);
        }
    }

    if info.Type == SHAPE_COLOR
        && rgba.chunks_exact(4).all(|p| p[3] == 0)
        && rgba.chunks_exact(4).any(|p| p[0] != 0 || p[1] != 0 || p[2] != 0)
    {
        for p in rgba.chunks_exact_mut(4) {
            if p[0] != 0 || p[1] != 0 || p[2] != 0 {
                p[3] = 255;
            }
        }
    }

    if invert.iter().any(|v| v.is_some()) {
        let filled_xor = has_filled_invert_region(&invert, wu, hu)
            || invert_touches_dark_outline(&rgba, &invert, wu, hu);
        if filled_xor {
            for (idx, inv) in invert.iter().enumerate() {
                if let Some([r, g, b]) = *inv {
                    let o = idx * 4;
                    rgba[o..o + 4].copy_from_slice(&[r, g, b, 255]);
                }
            }
            halo(&mut rgba, &invert, wu, hu, [0, 0, 0, 255]);
        } else {
            halo(&mut rgba, &invert, wu, hu, [255, 255, 255, 255]);
        }
    }

    Some(CursorShape {
        width: w,
        height: h,
        hot_x: info.HotSpot.x,
        hot_y: info.HotSpot.y,
        kind: info.Type,
        rgba,
    })
}

/// True when the XOR mask contains at least one solid 4x4 block (a filled shape
/// such as a hand palm or arrow body, rather than a 1–3 px I-beam/crosshair).
fn has_filled_invert_region(invert: &[Option<[u8; 3]>], w: usize, h: usize) -> bool {
    if w < 4 || h < 4 {
        return false;
    }
    for y in 0..=h - 4 {
        for x in 0..=w - 4 {
            if (0..4).all(|dy| (0..4).all(|dx| invert[(y + dy) * w + (x + dx)].is_some())) {
                return true;
            }
        }
    }
    false
}

/// True when an XOR pixel directly neighbors a non-XOR opaque dark pixel
/// (i.e. the cursor already drew a dark outline around an XOR interior).
fn invert_touches_dark_outline(
    rgba: &[u8],
    invert: &[Option<[u8; 3]>],
    w: usize,
    h: usize,
) -> bool {
    for y in 0..h {
        for x in 0..w {
            if invert[y * w + x].is_none() {
                continue;
            }
            for ny in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                for nx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                    let nidx = ny * w + nx;
                    if invert[nidx].is_some() {
                        continue;
                    }
                    let o = nidx * 4;
                    if rgba[o + 3] >= 200
                        && (rgba[o] as u16 + rgba[o + 1] as u16 + rgba[o + 2] as u16) < 128
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Turn transparent pixels next to an inverting pixel into `outline` colour.
fn halo(rgba: &mut [u8], invert: &[Option<[u8; 3]>], w: usize, h: usize, outline: [u8; 4]) {
    for y in 0..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            if rgba[o + 3] != 0 {
                continue;
            }
            let near = (y.saturating_sub(1)..=(y + 1).min(h - 1))
                .any(|ny| (x.saturating_sub(1)..=(x + 1).min(w - 1)).any(|nx| invert[ny * w + nx].is_some()));
            if near {
                rgba[o..o + 4].copy_from_slice(&outline);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::POINT;

    #[test]
    fn monochrome_shape() {
        // 8x1 cursor: AND row then XOR row.
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: SHAPE_MONOCHROME,
            Width: 8,
            Height: 2,
            Pitch: 1,
            HotSpot: POINT { x: 1, y: 0 },
        };
        let buf = [0b1100_0000u8, 0b1010_0000u8];
        let s = convert_pointer_shape(&info, &buf).unwrap();
        assert_eq!((s.width, s.height, s.hot_x), (8, 1, 1));
        assert_eq!(&s.rgba[0..4], &[0, 0, 0, 255]); // and=1 xor=1 -> black
        assert_eq!(&s.rgba[4..8], &[255, 255, 255, 255]); // and=1 xor=0 next to an invert pixel -> halo
        assert_eq!(&s.rgba[8..12], &[255, 255, 255, 255]); // and=0 xor=1 -> white
        assert_eq!(&s.rgba[12..16], &[0, 0, 0, 255]); // and=0 xor=0 -> black
    }

    #[test]
    fn inverting_beam_gets_a_halo() {
        // 3x3, only the middle pixel inverts the screen.
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: SHAPE_MONOCHROME,
            Width: 3,
            Height: 6,
            Pitch: 1,
            HotSpot: POINT::default(),
        };
        let buf = [0xE0, 0xE0, 0xE0, 0x00, 0x40, 0x00];
        let s = convert_pointer_shape(&info, &buf).unwrap();
        for i in 0..9 {
            let px = &s.rgba[i * 4..i * 4 + 4];
            if i == 4 {
                assert_eq!(px, &[0, 0, 0, 255]);
            } else {
                assert_eq!(px, &[255, 255, 255, 255], "pixel {i}");
            }
        }
    }

    #[test]
    fn color_shape_swizzles_bgra() {
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: SHAPE_COLOR,
            Width: 1,
            Height: 1,
            Pitch: 4,
            HotSpot: POINT::default(),
        };
        let s = convert_pointer_shape(&info, &[1, 2, 3, 4]).unwrap();
        assert_eq!(s.rgba, vec![3, 2, 1, 4]);
    }

    #[test]
    fn filled_xor_shape_renders_white_with_black_outline() {
        // 6x6 masked-color shape with a 4x4 XOR-white interior (like a filled grabbing hand).
        let (w, h) = (6usize, 6usize);
        let mut buf = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                if (1..=4).contains(&x) && (1..=4).contains(&y) {
                    buf[o..o + 4].copy_from_slice(&[240, 240, 240, 0xFF]);
                } else {
                    buf[o..o + 4].copy_from_slice(&[0, 0, 0, 0xFF]);
                }
            }
        }
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: SHAPE_MASKED_COLOR,
            Width: w as u32,
            Height: h as u32,
            Pitch: (w * 4) as u32,
            HotSpot: POINT::default(),
        };
        let s = convert_pointer_shape(&info, &buf).unwrap();
        // Center pixel keeps its light fill instead of collapsing to black.
        let center = (2 * w + 2) * 4;
        assert_eq!(&s.rgba[center..center + 4], &[240, 240, 240, 255]);
        // Outer border pixel gets a crisp black halo.
        let border = (0 * w + 2) * 4;
        assert_eq!(&s.rgba[border..border + 4], &[0, 0, 0, 255]);
    }

    #[test]
    fn masked_color_interpolated_alpha_stays_smooth() {
        let info = DXGI_OUTDUPL_POINTER_SHAPE_INFO {
            Type: SHAPE_MASKED_COLOR,
            Width: 1,
            Height: 1,
            Pitch: 4,
            HotSpot: POINT::default(),
        };
        // Premultiplied 50%-masked white edge pixel: BGRA = [120, 120, 120, 128] -> alpha = 127.
        let s = convert_pointer_shape(&info, &[120, 120, 120, 128]).unwrap();
        assert_eq!(s.rgba[3], 127);
        assert!(s.rgba[0] >= 238 && s.rgba[1] >= 238 && s.rgba[2] >= 238);
    }
}
