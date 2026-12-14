use std::{io, mem::size_of, path::Path, ptr::{null, null_mut}};
use windows_sys::{Win32::{Foundation::*, Graphics::{Gdi::*, GdiPlus::*}}, core::GUID};
use crate::win::wide;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect(pub i32, pub i32, pub i32, pub i32);

impl Rect {
    pub fn has(self, x: i32, y: i32) -> bool {
        let Self(left, top, width, height) = self;
        (left..left + width).contains(&x) && (top..top + height).contains(&y)
    }
}

pub struct GdiPlus(usize);
impl GdiPlus {
    pub fn start() -> io::Result<Self> {
        let mut token = 0;
        let mut input: GdiplusStartupInput = unsafe { std::mem::zeroed() };
        input.GdiplusVersion = 1;
        checked(unsafe { GdiplusStartup(&mut token, &input, null_mut()) })?;
        std::result::Result::Ok(Self(token))
    }
}
impl Drop for GdiPlus {
    fn drop(&mut self) { unsafe { GdiplusShutdown(self.0) }; }
}

fn checked(code: Status) -> io::Result<()> {
    if code == 0 { std::result::Result::Ok(()) } else { Err(io::Error::other(format!("GDI+ 状态 {code}"))) }
}

pub fn scale(dpi: u32, value: i32) -> i32 {
    (value * dpi as i32 + 48) / 96
}

#[derive(Clone, Copy)]
pub enum Font { Small, Body, Bold, Title, Heading, Mono }

pub struct Canvas {
    dc: HDC,
    graphics: *mut GpGraphics,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    pixels: *mut u8,
    fonts: [HFONT; 6],
    dpi: u32,
    width: i32,
    height: i32,
}

impl Canvas {
    pub fn new(dpi: u32, width: i32, height: i32) -> io::Result<Self> {
        unsafe {
            let width = scale(dpi, width);
            let height = scale(dpi, height);
            let dc = CreateCompatibleDC(null_mut());
            if dc.is_null() { return Err(io::Error::last_os_error()); }
            let mut info: BITMAPINFO = std::mem::zeroed();
            info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = width;
            info.bmiHeader.biHeight = -height;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB;
            let mut pixels = null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut pixels, null_mut(), 0);
            if bitmap.is_null() {
                DeleteDC(dc);
                return Err(io::Error::last_os_error());
            }
            let mut canvas = Self {
                dc, graphics: null_mut(), bitmap, old_bitmap: SelectObject(dc, bitmap),
                pixels: pixels.cast(), fonts: [null_mut(); 6], dpi, width, height,
            };
            checked(GdipCreateFromHDC(dc, &mut canvas.graphics))?;
            GdipSetSmoothingMode(canvas.graphics, SmoothingModeAntiAlias);
            SetBkMode(dc, TRANSPARENT as i32);
            for (slot, (height, bold, name)) in canvas.fonts.iter_mut().zip([
                (11, false, "Microsoft YaHei UI"), (12, false, "Microsoft YaHei UI"),
                (12, true, "Microsoft YaHei UI"), (21, true, "Microsoft YaHei UI"),
                (15, true, "Microsoft YaHei UI"), (12, false, "Consolas"),
            ]) {
                *slot = CreateFontW(-scale(dpi, height), 0, 0, 0, if bold { 700 } else { 400 },
                    0, 0, 0, DEFAULT_CHARSET.into(), OUT_DEFAULT_PRECIS.into(),
                    CLIP_DEFAULT_PRECIS.into(), CLEARTYPE_QUALITY.into(), 0, wide(name).as_ptr());
            }
            std::result::Result::Ok(canvas)
        }
    }

    fn x(&self, value: i32) -> i32 { scale(self.dpi, value) }
    fn f(&self, value: i32) -> f32 { value as f32 * self.dpi as f32 / 96.0 }

    fn rect(&self, Rect(x, y, w, h): Rect) -> RECT {
        RECT { left: self.x(x), top: self.x(y), right: self.x(x + w), bottom: self.x(y + h) }
    }

    fn flush(&self) {
        unsafe { GdipFlush(self.graphics, FlushIntentionSync); GdiFlush(); }
    }

    pub fn fill(&self, rect: Rect, color: u32) {
        self.flush();
        unsafe {
            let brush = CreateSolidBrush(colorref(color));
            FillRect(self.dc, &self.rect(rect), brush);
            DeleteObject(brush);
        }
    }

    pub fn rounded(&self, Rect(x, y, w, h): Rect, radius: i32, fill: u32, border: u32) {
        unsafe {
            GdiFlush();
            let mut path = null_mut();
            GdipCreatePath(FillModeAlternate, &mut path);
            let d = self.f((radius * 2).min(w).min(h));
            let (x, y, w, h) = (self.f(x) + 0.5, self.f(y) + 0.5, self.f(w) - 1.0, self.f(h) - 1.0);
            for (left, top, angle) in [
                (x, y, 180.0), (x + w - d, y, 270.0),
                (x + w - d, y + h - d, 0.0), (x, y + h - d, 90.0),
            ] {
                GdipAddPathArc(path, left, top, d, d, angle, 90.0);
            }
            GdipClosePathFigure(path);
            let mut brush = null_mut();
            GdipCreateSolidFill(0xff000000 | fill, &mut brush);
            GdipFillPath(self.graphics, brush.cast(), path);
            GdipDeleteBrush(brush.cast());
            if border != fill {
                let mut pen = null_mut();
                GdipCreatePen1(0xff000000 | border, self.f(1), UnitPixel, &mut pen);
                GdipDrawPath(self.graphics, pen, path);
                GdipDeletePen(pen);
            }
            GdipDeletePath(path);
        }
    }

    pub fn line(&self, points: &[(i32, i32)], color: u32, thickness: f32) {
        unsafe {
            GdiFlush();
            let mut pen = null_mut();
            GdipCreatePen1(0xff000000 | color, thickness * self.dpi as f32 / 96.0, UnitPixel, &mut pen);
            GdipSetPenLineJoin(pen, LineJoinRound);
            let points: Vec<_> = points.iter().map(|&(x, y)| PointF { X: self.f(x), Y: self.f(y) }).collect();
            GdipDrawLines(self.graphics, pen, points.as_ptr(), points.len() as i32);
            GdipDeletePen(pen);
        }
    }

    pub fn text(&self, rect: Rect, text: &str, font: Font, color: u32, alignment: u32) {
        self.flush();
        let text = wide(text);
        unsafe {
            let previous = SelectObject(self.dc, self.fonts[font as usize]);
            SetTextColor(self.dc, colorref(color));
            let mut rect = self.rect(rect);
            DrawTextW(self.dc, text.as_ptr(), text.len() as i32 - 1, &mut rect,
                alignment | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS);
            SelectObject(self.dc, previous);
        }
    }

    pub fn measured(&self, text: &str, font: Font) -> i32 {
        let text = wide(text);
        unsafe {
            let previous = SelectObject(self.dc, self.fonts[font as usize]);
            let mut size = SIZE::default();
            GetTextExtentPoint32W(self.dc, text.as_ptr(), text.len() as i32 - 1, &mut size);
            SelectObject(self.dc, previous);
            (size.cx * 96 + self.dpi as i32 - 1) / self.dpi as i32
        }
    }

    pub fn blit(&self, dc: HDC) {
        self.flush();
        unsafe { BitBlt(dc, 0, 0, self.width, self.height, self.dc, 0, 0, SRCCOPY) };
    }

    pub fn png(&self, path: &Path) -> io::Result<()> {
        self.flush();
        const ENCODER: GUID = GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);
        const PIXEL_FORMAT_32BPP_RGB: i32 = 0x22009;
        unsafe {
            let mut image = null_mut();
            checked(GdipCreateBitmapFromScan0(self.width, self.height, self.width * 4,
                PIXEL_FORMAT_32BPP_RGB, self.pixels, &mut image))?;
            let code = GdipSaveImageToFile(image.cast(), wide(path).as_ptr(), &ENCODER, null());
            GdipDisposeImage(image.cast());
            checked(code)
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            if !self.graphics.is_null() { GdipDeleteGraphics(self.graphics); }
            SelectObject(self.dc, self.old_bitmap);
            DeleteObject(self.bitmap);
            for font in self.fonts { if !font.is_null() { DeleteObject(font); } }
            DeleteDC(self.dc);
        }
    }
}

fn colorref(value: u32) -> u32 {
    ((value & 255) << 16) | (value & 0xff00) | (value >> 16)
}
