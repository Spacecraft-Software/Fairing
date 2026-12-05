// SPDX-FileCopyrightText: 2026 Mohamed Hammad <Mohamed.Hammad@SpacecraftSoftware.org>
// SPDX-License-Identifier: GPL-3.0-or-later
// Rust guideline compliant 2026-05-18

//! The legacy framebuffer, `/dev/fb0`, without a single ioctl (FRN-SRS-002).
//!
//! Geometry comes from sysfs (`modes`, `virtual_size`, `bits_per_pixel`,
//! `stride`) and pixels go in with positional writes, so the whole backend is
//! plain file I/O in safe Rust. Only 32-bit depths are driven; the byte order
//! is the little-endian `XRGB8888` that DRM's fbdev emulation produces by
//! construction at 32 bpp (a bare `efifb` on RGB-ordered firmware is the one
//! known exception). The contents found on the device are saved on open and
//! written back on close, so a preview leaves the console as it was; the
//! console cursor blink is paused through sysfs for the same reason, where
//! that attribute is writable. What this backend cannot do without an ioctl is
//! put the VT into `KD_GRAPHICS`: while the console stays in text mode, kernel
//! messages and anything written to the console land in the same buffer. The
//! boot path runs with `quiet`, and `preview` holds its own diagnostics until
//! the frame loop is over; a graphics-mode switch through a qualified crate is
//! an M2 decision.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};

use crate::backend::{Backend, BackendKind};
use crate::fault::{RenderError, RenderErrorKind};
use crate::frame::{BYTES_PER_PIXEL, Frame, PixelFormat};
use crate::geometry::{Size, to_usize};

/// Where the kernel describes the first framebuffer.
pub const DEFAULT_SYSFS: &str = "/sys/class/graphics/fb0";
/// The first framebuffer device.
pub const DEFAULT_DEVICE: &str = "/dev/fb0";
/// The fbcon cursor-blink switch (`0` pauses the 200 ms cursor timer).
pub const CURSOR_BLINK: &str = "/sys/class/graphics/fbcon/cursor_blink";
/// Largest dimension accepted from sysfs; anything bigger is a corrupt attribute, not a panel.
const MAX_DIMENSION: u32 = 16_384;
/// Largest console image saved for restoration; above it the console is not restored.
const MAX_SAVED_BYTES: usize = 64 * 1024 * 1024;

/// The sysfs facts the backend needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FbInfo {
    /// Visible size: the `mode` attribute, else the first `modes` line, else `virtual_size`.
    pub size: Size,
    /// Colour depth.
    pub bits_per_pixel: u32,
    /// Bytes per scanline.
    pub stride: usize,
    /// The driver's identification (`fix.id`), e.g. `simpledrmdrmfb` or `EFI VGA`.
    pub name: String,
}

impl FbInfo {
    /// Reads the geometry attributes from a sysfs directory.
    ///
    /// The kernel publishes no `xres`/`yres`. The current mode is the `mode`
    /// attribute when fbcon has set one (`U:1920x1080p-0`); otherwise the first
    /// `modes` line is the registration mode, and the last resort is
    /// `virtual_size`, which can exceed the panel on multi-head devices.
    ///
    /// # Errors
    ///
    /// [`RenderErrorKind::NotFound`] when the attributes are missing,
    /// [`RenderErrorKind::Unsupported`] when they do not parse, exceed sane
    /// bounds, the stride is too short, or the device is not running.
    pub fn read(sysfs: &Path) -> Result<Self, RenderError> {
        let attribute = |name: &str| -> Result<String, RenderError> {
            std::fs::read_to_string(sysfs.join(name))
                .map(|s| s.trim().to_owned())
                .map_err(|e| {
                    RenderError::from_io(format!("read `{}`", sysfs.join(name).display()), e)
                })
        };
        let unsupported = |what: String| RenderError::new(RenderErrorKind::Unsupported, what);
        let virtual_size = attribute("virtual_size")?;
        let (width, height) = parse_pair(&virtual_size, ',')
            .ok_or_else(|| unsupported(format!("virtual_size `{virtual_size}` is not `W,H`")))?;
        let (width, height) = attribute("mode")
            .ok()
            .filter(|mode| !mode.is_empty())
            .and_then(|mode| parse_mode_line(&mode))
            .or_else(|| {
                attribute("modes")
                    .ok()
                    .and_then(|modes| modes.lines().next().and_then(parse_mode_line))
            })
            .unwrap_or((width, height));
        if width > MAX_DIMENSION || height > MAX_DIMENSION {
            return Err(unsupported(format!(
                "{width}x{height} exceeds {MAX_DIMENSION} pixels"
            )));
        }
        let size = Size::new(width, height)?;
        let bits_per_pixel = attribute("bits_per_pixel")?
            .parse::<u32>()
            .map_err(|e| unsupported(format!("bits_per_pixel does not parse: {e}")))?;
        let stride = attribute("stride")?
            .parse::<usize>()
            .map_err(|e| unsupported(format!("stride does not parse: {e}")))?;
        if stride < to_usize(width) * BYTES_PER_PIXEL && bits_per_pixel == 32 {
            return Err(unsupported(format!(
                "stride {stride} is shorter than {width} 32-bit pixels"
            )));
        }
        if stride > MAX_DIMENSION as usize * BYTES_PER_PIXEL * 2 {
            return Err(unsupported(format!("stride {stride} is implausible")));
        }
        // `state` is 0 while the device scans out; anything else is suspended.
        if let Ok(state) = attribute("state")
            && state != "0"
        {
            return Err(unsupported(format!(
                "framebuffer state is `{state}`, not running"
            )));
        }
        let name = attribute("name").unwrap_or_default();
        Ok(Self {
            size,
            bits_per_pixel,
            stride,
            name,
        })
    }
}

/// `W<sep>H` as two numbers.
fn parse_pair(text: &str, separator: char) -> Option<(u32, u32)> {
    let (w, h) = text.split_once(separator)?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// The resolution in a `modes` line such as `U:1920x1080p-60`.
pub(crate) fn parse_mode_line(line: &str) -> Option<(u32, u32)> {
    let (_, rest) = line.trim().split_once(':')?;
    let digits_end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == 'x'))
        .unwrap_or(rest.len());
    parse_pair(&rest[..digits_end], 'x')
}

/// `/dev/fb0` driven through positional writes.
pub struct FbdevBackend {
    device: File,
    path: PathBuf,
    info: FbInfo,
    saved: Vec<u8>,
    cursor_blink: Option<(PathBuf, String)>,
    presented: u64,
}

impl FbdevBackend {
    /// Opens the first framebuffer and pauses the console cursor.
    ///
    /// # Errors
    ///
    /// See [`FbdevBackend::open_at`].
    pub fn open() -> Result<Self, RenderError> {
        let mut backend = Self::open_at(Path::new(DEFAULT_SYSFS), Path::new(DEFAULT_DEVICE))?;
        backend.pause_cursor_blink(Path::new(CURSOR_BLINK));
        Ok(backend)
    }

    /// Opens the framebuffer described by `sysfs` at `device`.
    ///
    /// # Errors
    ///
    /// Sysfs failures as in [`FbInfo::read`]; [`RenderErrorKind::Unsupported`] for a
    /// depth other than 32 bits; the classified open error otherwise.
    pub fn open_at(sysfs: &Path, device: &Path) -> Result<Self, RenderError> {
        let info = FbInfo::read(sysfs)?;
        if info.bits_per_pixel != 32 {
            return Err(RenderError::new(
                RenderErrorKind::Unsupported,
                format!("{} bits per pixel; only 32 is driven", info.bits_per_pixel),
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(device)
            .map_err(|e| RenderError::from_io(format!("open `{}`", device.display()), e))?;
        // Save the console image for restoration; an implausibly large one is not
        // worth gigabytes of memory, so the console is simply not restored then.
        let image_bytes = info.stride * to_usize(info.size.height());
        let saved = if image_bytes <= MAX_SAVED_BYTES {
            read_all_at(&file, image_bytes)
                .map_err(|e| RenderError::from_io(format!("save `{}`", device.display()), e))?
        } else {
            Vec::new()
        };
        Ok(Self {
            device: file,
            path: device.to_owned(),
            info,
            saved,
            cursor_blink: None,
            presented: 0,
        })
    }

    /// Pauses the fbcon cursor timer through `switch` (best effort; restored on close).
    ///
    /// In `KD_TEXT` the console shares this buffer and its cursor would blink
    /// over the frame every 200 ms; a kernel without the attribute is left alone.
    pub fn pause_cursor_blink(&mut self, switch: &Path) {
        if let Ok(previous) = std::fs::read_to_string(switch)
            && std::fs::write(switch, "0\n").is_ok()
        {
            self.cursor_blink = Some((switch.to_owned(), previous));
        }
    }

    /// The device path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The sysfs facts the backend was opened with.
    #[must_use]
    pub const fn info(&self) -> &FbInfo {
        &self.info
    }

    /// Frames presented so far.
    #[must_use]
    pub const fn presented(&self) -> u64 {
        self.presented
    }
}

impl AsFd for FbdevBackend {
    /// The device descriptor, so a caller may `poll` it beside its own descriptors.
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.device.as_fd()
    }
}

impl Backend for FbdevBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Fbdev
    }

    fn size(&self) -> Size {
        self.info.size
    }

    fn format(&self) -> PixelFormat {
        PixelFormat::Xrgb8888
    }

    fn present(&mut self, frame: &Frame) -> Result<(), RenderError> {
        if frame.size() != self.info.size || frame.format() != PixelFormat::Xrgb8888 {
            return Err(RenderError::new(
                RenderErrorKind::InvalidGeometry,
                format!(
                    "frame is {} {} but the framebuffer is {} xrgb8888",
                    frame.size(),
                    frame.format(),
                    self.info.size
                ),
            )
            .on(BackendKind::Fbdev));
        }
        write_rows(&self.device, self.info.stride, frame)?;
        self.presented += 1;
        Ok(())
    }

    fn close(mut self) -> Result<(), RenderError> {
        self.restore()
            .map_err(|e| RenderError::from_io("restore the console", e).on(BackendKind::Fbdev))
    }
}

impl FbdevBackend {
    /// Writes the saved console image back and resumes the cursor, once.
    fn restore(&mut self) -> io::Result<()> {
        if let Some((switch, previous)) = self.cursor_blink.take() {
            let _ = std::fs::write(switch, previous);
        }
        let saved = std::mem::take(&mut self.saved);
        if saved.is_empty() {
            return Ok(());
        }
        self.device.write_all_at(&saved, 0)
    }
}

impl Drop for FbdevBackend {
    /// `close` is the orderly path; on an error path this still restores the console.
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

impl fmt::Debug for FbdevBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FbdevBackend")
            .field("path", &self.path)
            .field("info", &self.info)
            .field("saved_bytes", &self.saved.len())
            .field("cursor_blink_paused", &self.cursor_blink.is_some())
            .field("presented", &self.presented)
            .finish_non_exhaustive()
    }
}

/// Writes every row of `frame` at `stride` bytes apart, from offset 0.
fn write_rows(device: &File, stride: usize, frame: &Frame) -> Result<(), RenderError> {
    for y in 0..frame.size().height() {
        let Some(row) = frame.row(y) else { break };
        let offset = u64::try_from(to_usize(y) * stride).unwrap_or(u64::MAX);
        device.write_all_at(row, offset).map_err(|e| {
            RenderError::from_io(format!("write row {y}"), e).on(BackendKind::Fbdev)
        })?;
    }
    Ok(())
}

/// Copies `frame` into the text console's framebuffer and leaves it there:
/// nothing is saved first and nothing is restored after.
///
/// When a DRM client lets the display go, the kernel scans out its console's
/// framebuffer again. The initrd splash calls this just before it does so at
/// switch-root, so the kernel brings back the splash's last frame rather than
/// a black console, until the stage-2 splash draws (FRN-SRS-110).
///
/// Only the console a DRM driver provides is written (its `name` ends in
/// `drmfb`, as `simpledrmdrmfb` or `i915drmfb` do): that buffer is the one the
/// driver puts back on the screen. A firmware framebuffer such as `EFI VGA`
/// is not the DRM device's console and is left alone.
///
/// Implements: FRN-SRS-110
///
/// # Errors
///
/// Sysfs failures as in [`FbInfo::read`]; [`RenderErrorKind::Unsupported`]
/// for a framebuffer that is not a DRM driver's console or is not 32 bits deep;
/// [`RenderErrorKind::InvalidGeometry`] when `frame` is not an `xrgb8888` frame
/// of the framebuffer's size; the classified open or write error otherwise.
pub fn leave_frame(sysfs: &Path, device: &Path, frame: &Frame) -> Result<(), RenderError> {
    let info = FbInfo::read(sysfs)?;
    if !info.name.ends_with("drmfb") {
        return Err(RenderError::new(
            RenderErrorKind::Unsupported,
            format!("framebuffer `{}` is not a DRM driver's console", info.name),
        )
        .on(BackendKind::Fbdev));
    }
    if info.bits_per_pixel != 32 {
        return Err(RenderError::new(
            RenderErrorKind::Unsupported,
            format!("{} bits per pixel; only 32 is driven", info.bits_per_pixel),
        )
        .on(BackendKind::Fbdev));
    }
    if frame.size() != info.size || frame.format() != PixelFormat::Xrgb8888 {
        return Err(RenderError::new(
            RenderErrorKind::InvalidGeometry,
            format!(
                "frame is {} {} but the console is {} xrgb8888",
                frame.size(),
                frame.format(),
                info.size
            ),
        )
        .on(BackendKind::Fbdev));
    }
    let file = OpenOptions::new()
        .write(true)
        .open(device)
        .map_err(|e| RenderError::from_io(format!("open `{}`", device.display()), e))?;
    write_rows(&file, info.stride, frame)
}

/// Reads up to `len` bytes from offset 0, stopping early at end of file.
fn read_all_at(file: &File, len: usize) -> io::Result<Vec<u8>> {
    let mut buffer = vec![0_u8; len];
    let mut filled = 0;
    while filled < len {
        match file.read_at(
            &mut buffer[filled..],
            u64::try_from(filled).unwrap_or(u64::MAX),
        ) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buffer.truncate(filled);
    Ok(buffer)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use fairing_theme::Rgb;
    use tempfile::TempDir;

    use super::*;

    fn fake_sysfs(dir: &Path, virtual_size: &str, bpp: &str, stride: &str) {
        std::fs::write(dir.join("virtual_size"), format!("{virtual_size}\n"))
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.join("bits_per_pixel"), format!("{bpp}\n"))
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.join("stride"), format!("{stride}\n")).unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn sysfs_attributes_are_parsed() {
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        fake_sysfs(dir.path(), "1920,1080", "32", "7680");
        let info = FbInfo::read(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(info.size.width(), 1920);
        assert_eq!(info.size.height(), 1080);
        assert_eq!((info.bits_per_pixel, info.stride), (32, 7680));
        assert_eq!(info.name, "");

        // The visible size comes from `modes` when present; `name` and `state` are read.
        std::fs::write(dir.path().join("modes"), "U:1280x800p-0\nV:640x480p-60\n")
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.path().join("name"), "simpledrmdrmfb\n")
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.path().join("state"), "0\n").unwrap_or_else(|e| panic!("{e}"));
        let info = FbInfo::read(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((info.size.width(), info.size.height()), (1280, 800));
        assert_eq!(info.name, "simpledrmdrmfb");
        std::fs::write(dir.path().join("mode"), "U:1024x600p-0\n")
            .unwrap_or_else(|e| panic!("{e}"));
        let info = FbInfo::read(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((info.size.width(), info.size.height()), (1024, 600));
        std::fs::write(dir.path().join("mode"), "\n").unwrap_or_else(|e| panic!("{e}"));
        let info = FbInfo::read(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!((info.size.width(), info.size.height()), (1280, 800));
        std::fs::remove_file(dir.path().join("mode")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.path().join("state"), "1\n").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            FbInfo::read(dir.path()).err().map(|e| e.kind()),
            Some(RenderErrorKind::Unsupported)
        );
        std::fs::remove_file(dir.path().join("state")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::remove_file(dir.path().join("modes")).unwrap_or_else(|e| panic!("{e}"));
        fake_sysfs(dir.path(), "99999,1080", "32", "7680");
        assert_eq!(
            FbInfo::read(dir.path()).err().map(|e| e.kind()),
            Some(RenderErrorKind::Unsupported)
        );

        fake_sysfs(dir.path(), "1920x1080", "32", "7680");
        assert_eq!(
            FbInfo::read(dir.path()).err().map(|e| e.kind()),
            Some(RenderErrorKind::Unsupported)
        );
        fake_sysfs(dir.path(), "1920,1080", "32", "100");
        assert_eq!(
            FbInfo::read(dir.path()).err().map(|e| e.kind()),
            Some(RenderErrorKind::Unsupported)
        );
        let missing = FbInfo::read(&dir.path().join("nope"))
            .err()
            .map(|e| e.kind());
        assert_eq!(missing, Some(RenderErrorKind::NotFound));
    }

    #[test]
    fn presents_rows_at_the_stride_and_restores_on_close() {
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let stride = 4 * 4 + 8; // four pixels plus padding
        fake_sysfs(dir.path(), "4,2", "32", &stride.to_string());
        let device = dir.path().join("fb0");
        let original: Vec<u8> = (0..u8::try_from(stride * 2).unwrap_or(u8::MAX)).collect();
        File::create(&device)
            .and_then(|mut f| f.write_all(&original))
            .unwrap_or_else(|e| panic!("{e}"));

        let mut backend =
            FbdevBackend::open_at(dir.path(), &device).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(backend.format(), PixelFormat::Xrgb8888);
        assert_eq!(backend.path(), device);
        let size = Size::new(4, 2).unwrap_or_else(|e| panic!("{e}"));
        let mut frame = Frame::new(size, PixelFormat::Xrgb8888).unwrap_or_else(|e| panic!("{e}"));
        let color = Rgb::new(0x11, 0x22, 0x33);
        let paint = frame.paint(color, false);
        let rect = tiny_skia::Rect::from_xywh(0.0, 0.0, 4.0, 2.0).unwrap_or_else(|| panic!("rect"));
        frame
            .pixmap_mut()
            .fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
        backend.present(&frame).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(backend.presented(), 1);

        let written = std::fs::read(&device).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            &written[..4],
            &[0x33, 0x22, 0x11, 0xFF],
            "first pixel, XRGB order"
        );
        assert_eq!(
            &written[stride..stride + 4],
            &[0x33, 0x22, 0x11, 0xFF],
            "second row at stride"
        );
        assert_eq!(
            &written[16..stride],
            &original[16..stride],
            "padding untouched"
        );

        let wrong = Frame::new(size, PixelFormat::Rgba8888).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            backend.present(&wrong).err().map(|e| e.kind()),
            Some(RenderErrorKind::InvalidGeometry)
        );

        backend.close().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            std::fs::read(&device).unwrap_or_else(|e| panic!("{e}")),
            original,
            "restored"
        );

        // Dropping without `close` restores too (the preview error path).
        let mut backend =
            FbdevBackend::open_at(dir.path(), &device).unwrap_or_else(|e| panic!("{e}"));
        backend.present(&frame).unwrap_or_else(|e| panic!("{e}"));
        assert_ne!(
            std::fs::read(&device).unwrap_or_else(|e| panic!("{e}")),
            original
        );
        let shown = format!("{backend:?}");
        assert!(
            shown.contains("saved_bytes") && !shown.contains("[0, 1, 2"),
            "{shown}"
        );
        drop(backend);
        assert_eq!(
            std::fs::read(&device).unwrap_or_else(|e| panic!("{e}")),
            original,
            "restored on drop"
        );
    }

    /// A 4x2 `xrgb8888` frame filled with `color`.
    fn filled(color: Rgb) -> Frame {
        let size = Size::new(4, 2).unwrap_or_else(|e| panic!("{e}"));
        let mut frame = Frame::new(size, PixelFormat::Xrgb8888).unwrap_or_else(|e| panic!("{e}"));
        let paint = frame.paint(color, false);
        let rect = tiny_skia::Rect::from_xywh(0.0, 0.0, 4.0, 2.0).unwrap_or_else(|| panic!("rect"));
        frame
            .pixmap_mut()
            .fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
        frame
    }

    #[test]
    fn the_frame_is_left_on_a_drm_console() {
        // Verifies: FRN-SRS-110
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let stride = 4 * 4 + 8;
        fake_sysfs(dir.path(), "4,2", "32", &stride.to_string());
        std::fs::write(dir.path().join("name"), "i915drmfb\n").unwrap_or_else(|e| panic!("{e}"));
        let device = dir.path().join("fb0");
        let original = vec![0x5A_u8; stride * 2];
        std::fs::write(&device, &original).unwrap_or_else(|e| panic!("{e}"));

        leave_frame(dir.path(), &device, &filled(Rgb::new(0x11, 0x22, 0x33)))
            .unwrap_or_else(|e| panic!("{e}"));
        let written = std::fs::read(&device).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(&written[..4], &[0x33, 0x22, 0x11, 0xFF], "first pixel");
        assert_eq!(&written[12..16], &[0x33, 0x22, 0x11, 0xFF], "last of row 0");
        assert_eq!(
            &written[stride..stride + 4],
            &[0x33, 0x22, 0x11, 0xFF],
            "row 1 at stride"
        );
        assert_eq!(
            &written[16..stride],
            &original[16..stride],
            "padding untouched"
        );
        assert_eq!(written.len(), original.len(), "nothing appended");
    }

    #[test]
    fn only_a_drm_console_of_the_frames_shape_is_written() {
        // Verifies: FRN-SRS-110
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        fake_sysfs(dir.path(), "4,2", "32", "16");
        let device = dir.path().join("fb0");
        let original = vec![0x5A_u8; 32];
        std::fs::write(&device, &original).unwrap_or_else(|e| panic!("{e}"));
        let frame = filled(Rgb::new(1, 2, 3));
        let kind = |frame: &Frame| {
            leave_frame(dir.path(), &device, frame)
                .err()
                .map(|e| e.kind())
        };

        // No name, then a firmware framebuffer: not the DRM device's console.
        assert_eq!(kind(&frame), Some(RenderErrorKind::Unsupported));
        std::fs::write(dir.path().join("name"), "EFI VGA\n").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(kind(&frame), Some(RenderErrorKind::Unsupported));

        std::fs::write(dir.path().join("name"), "simpledrmdrmfb\n")
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.path().join("bits_per_pixel"), "16\n").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(kind(&frame), Some(RenderErrorKind::Unsupported));
        std::fs::write(dir.path().join("bits_per_pixel"), "32\n").unwrap_or_else(|e| panic!("{e}"));

        let rgba =
            Frame::new(frame.size(), PixelFormat::Rgba8888).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(kind(&rgba), Some(RenderErrorKind::InvalidGeometry));
        let small = Frame::new(
            Size::new(2, 2).unwrap_or_else(|e| panic!("{e}")),
            PixelFormat::Xrgb8888,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(kind(&small), Some(RenderErrorKind::InvalidGeometry));
        assert_eq!(
            std::fs::read(&device).unwrap_or_else(|e| panic!("{e}")),
            original,
            "a refused frame writes nothing"
        );

        // A missing device is an open error, never created.
        let absent = dir.path().join("absent");
        assert!(leave_frame(dir.path(), &absent, &frame).is_err());
        assert!(!absent.exists());
    }

    #[test]
    fn mode_lines_parse() {
        assert_eq!(parse_mode_line("U:1920x1080p-0"), Some((1920, 1080)));
        assert_eq!(parse_mode_line("D:1024x768i-60\n"), Some((1024, 768)));
        assert_eq!(parse_mode_line("garbage"), None);
        assert_eq!(parse_mode_line("U:1920"), None);
    }

    #[test]
    fn cursor_blink_is_paused_and_restored() {
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        fake_sysfs(dir.path(), "4,1", "32", "16");
        let device = dir.path().join("fb0");
        File::create(&device)
            .and_then(|mut f| f.write_all(&[0; 16]))
            .unwrap_or_else(|e| panic!("{e}"));
        let switch = dir.path().join("cursor_blink");
        std::fs::write(&switch, "1\n").unwrap_or_else(|e| panic!("{e}"));
        let mut backend =
            FbdevBackend::open_at(dir.path(), &device).unwrap_or_else(|e| panic!("{e}"));
        backend.pause_cursor_blink(&switch);
        assert_eq!(std::fs::read_to_string(&switch).unwrap_or_default(), "0\n");
        backend.close().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(std::fs::read_to_string(&switch).unwrap_or_default(), "1\n");
        // A missing switch is simply skipped.
        let mut backend =
            FbdevBackend::open_at(dir.path(), &device).unwrap_or_else(|e| panic!("{e}"));
        backend.pause_cursor_blink(&dir.path().join("absent"));
        backend.close().unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn unsupported_depth_is_refused_before_opening_the_device() {
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        fake_sysfs(dir.path(), "4,2", "16", "8");
        let error = FbdevBackend::open_at(dir.path(), &dir.path().join("absent"))
            .err()
            .unwrap_or_else(|| panic!("expected error"));
        assert_eq!(error.kind(), RenderErrorKind::Unsupported);
    }
}
