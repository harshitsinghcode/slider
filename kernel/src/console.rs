//! Text console on the linear framebuffer.
//!
//! The bootloader hands over a plain slab of pixels — no GPU, no text mode, no
//! driver. Everything above a byte-per-colour-channel is ours to build: glyphs,
//! cursor, scrolling, colour.
//!
//! Deliberately a fixed text grid rather than a windowing system. Slider's UI
//! is one screen showing who is working and what it costs (DESIGN.md §6);
//! adding overlapping windows would make it a weaker desktop instead of a
//! stronger control room.

use bootloader_api::info::{FrameBufferInfo, PixelFormat};
use core::fmt;
use noto_sans_mono_bitmap::{get_raster, get_raster_width, FontWeight, RasterHeight};
use spin::Mutex;

const FONT_HEIGHT: RasterHeight = RasterHeight::Size16;
const FONT_WEIGHT: FontWeight = FontWeight::Regular;
const LINE_SPACING: usize = 2;
const MARGIN: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Color(pub u8, pub u8, pub u8);

pub const FG: Color = Color(0xC8, 0xCC, 0xD4);
pub const DIM: Color = Color(0x6A, 0x71, 0x7D);
pub const ACCENT: Color = Color(0x7A, 0xC7, 0xA3);
pub const WARN: Color = Color(0xE0, 0xA0, 0x5A);
pub const DANGER: Color = Color(0xD9, 0x6B, 0x6B);
pub const BG: Color = Color(0x0E, 0x10, 0x14);

pub struct Console {
    buffer: &'static mut [u8],
    info: FrameBufferInfo,
    x: usize,
    y: usize,
    color: Color,
}

impl Console {
    /// # Safety
    /// `buffer` must be the framebuffer the bootloader mapped, and only one
    /// Console may exist for it.
    pub unsafe fn new(buffer: &'static mut [u8], info: FrameBufferInfo) -> Console {
        let mut console = Console {
            buffer,
            info,
            x: MARGIN,
            y: MARGIN,
            color: FG,
        };
        console.clear();
        console
    }

    pub fn clear(&mut self) {
        self.x = MARGIN;
        self.y = MARGIN;
        for i in 0..self.buffer.len() {
            self.buffer[i] = 0;
        }
        // Paint the background explicitly rather than relying on zeroes, so the
        // palette is honoured whatever the pixel format says.
        for y in 0..self.info.height {
            for x in 0..self.info.width {
                self.set_pixel(x, y, BG, 255);
            }
        }
    }

    pub fn set_color(&mut self, color: Color) {
        self.color = color;
    }

    fn line_height(&self) -> usize {
        FONT_HEIGHT.val() + LINE_SPACING
    }

    fn newline(&mut self) {
        self.x = MARGIN;
        self.y += self.line_height();

        if self.y + self.line_height() >= self.info.height {
            self.scroll();
        }
    }

    /// Copy the framebuffer up by one line. Slow — a full-screen memmove per
    /// line — but correctness first; a dirty-region redraw belongs with the
    /// real shell in M8.
    fn scroll(&mut self) {
        let shift = self.line_height() * self.info.stride * self.info.bytes_per_pixel;
        let len = self.buffer.len();

        self.buffer.copy_within(shift..len, 0);
        for byte in &mut self.buffer[len - shift..] {
            *byte = 0;
        }

        self.y -= self.line_height();
    }

    pub fn write_char(&mut self, c: char) {
        match c {
            '\n' => self.newline(),
            '\r' => self.x = MARGIN,
            c => {
                let width = get_raster_width(FONT_WEIGHT, FONT_HEIGHT);
                if self.x + width >= self.info.width {
                    self.newline();
                }

                // Unmapped codepoints fall back to '?' rather than vanishing —
                // a silent gap looks like a rendering bug.
                let raster = get_raster(c, FONT_WEIGHT, FONT_HEIGHT)
                    .or_else(|| get_raster('?', FONT_WEIGHT, FONT_HEIGHT));

                if let Some(raster) = raster {
                    for (dy, row) in raster.raster().iter().enumerate() {
                        for (dx, &intensity) in row.iter().enumerate() {
                            if intensity > 0 {
                                self.set_pixel(self.x + dx, self.y + dy, self.color, intensity);
                            }
                        }
                    }
                }

                self.x += width;
            }
        }
    }

    /// Blend `color` toward the background by `intensity`. The font is
    /// antialiased, so writing full-strength pixels would look chunky.
    fn set_pixel(&mut self, x: usize, y: usize, color: Color, intensity: u8) {
        if x >= self.info.width || y >= self.info.height {
            return;
        }

        let blend = |c: u8, bg: u8| -> u8 {
            let a = intensity as u16;
            (((c as u16 * a) + (bg as u16 * (255 - a))) / 255) as u8
        };

        let (r, g, b) = (
            blend(color.0, BG.0),
            blend(color.1, BG.1),
            blend(color.2, BG.2),
        );

        let offset = (y * self.info.stride + x) * self.info.bytes_per_pixel;
        if offset + self.info.bytes_per_pixel > self.buffer.len() {
            return;
        }

        let px = &mut self.buffer[offset..offset + self.info.bytes_per_pixel];
        match self.info.pixel_format {
            PixelFormat::Rgb => {
                px[0] = r;
                px[1] = g;
                px[2] = b;
            }
            PixelFormat::Bgr => {
                px[0] = b;
                px[1] = g;
                px[2] = r;
            }
            PixelFormat::U8 => {
                // Greyscale: standard luma weights.
                px[0] = ((r as u16 * 77 + g as u16 * 150 + b as u16 * 29) >> 8) as u8;
            }
            _ => {}
        }
    }

    /// Solid block at the cursor. Drawn as pixels rather than a glyph — the
    /// embedded font is basic-latin only, so U+2588 would come out as '?'.
    pub fn draw_cursor(&mut self) {
        let width = get_raster_width(FONT_WEIGHT, FONT_HEIGHT);
        let height = FONT_HEIGHT.val();
        for y in self.y + 2..self.y + height - 2 {
            for x in self.x..self.x + width {
                self.set_pixel(x, y, self.color, 200);
            }
        }
    }

    /// Erase from the cursor to the end of the current line.
    pub fn clear_to_end_of_line(&mut self) {
        let height = FONT_HEIGHT.val();
        for y in self.y..self.y + height {
            for x in self.x..self.info.width {
                self.set_pixel(x, y, BG, 255);
            }
        }
    }

    pub fn set_cursor(&mut self, column: usize, row: usize) {
        let width = get_raster_width(FONT_WEIGHT, FONT_HEIGHT);
        self.x = MARGIN + column * width;
        self.y = MARGIN + row * self.line_height();
    }
}

impl fmt::Write for Console {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            self.write_char(c);
        }
        Ok(())
    }
}

pub static CONSOLE: Mutex<Option<Console>> = Mutex::new(None);

/// # Safety
/// See `Console::new`.
pub unsafe fn init(buffer: &'static mut [u8], info: FrameBufferInfo) {
    let console = unsafe { Console::new(buffer, info) };
    *CONSOLE.lock() = Some(console);
}

/// Run `f` against the console with interrupts masked.
///
/// The keyboard handler draws too, and it would otherwise deadlock the moment
/// it interrupted a print that already held the lock — the same hazard the
/// serial port has.
pub fn with<R>(f: impl FnOnce(&mut Console) -> R) -> Option<R> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        CONSOLE.lock().as_mut().map(f)
    })
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments, color: Color) {
    use fmt::Write;
    with(|console| {
        console.set_color(color);
        let _ = console.write_fmt(args);
    });
}

/// Write to the screen. `serial_println!` still goes to the host log; this is
/// what a person sitting in front of Slider actually sees.
#[macro_export]
macro_rules! screen_print {
    ($color:expr, $($arg:tt)*) => {
        $crate::console::_print(format_args!($($arg)*), $color)
    };
}

#[macro_export]
macro_rules! screen_println {
    ()             => { $crate::screen_print!($crate::console::FG, "\n") };
    ($color:expr, $fmt:expr) => {
        $crate::screen_print!($color, concat!($fmt, "\n"))
    };
    ($color:expr, $fmt:expr, $($arg:tt)*) => {
        $crate::screen_print!($color, concat!($fmt, "\n"), $($arg)*)
    };
}
