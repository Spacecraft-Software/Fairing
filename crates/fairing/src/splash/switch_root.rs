// SPDX-FileCopyrightText: 2026 Mohamed Hammad <Mohamed.Hammad@SpacecraftSoftware.org>
// SPDX-License-Identifier: GPL-3.0-or-later
// Rust guideline compliant 2026-05-18

//! The screen across switch-root.
//!
//! The initrd splash stops just before switch-root, and the stage-2 splash
//! draws again only once the real system has loaded its modules and
//! triggered udev, about a second later. When the initrd splash lets the
//! display go, the kernel scans out its text console again, and that console
//! is black: the boot showed the logo, then a black second, then the logo.
//!
//! So at switch-root, while it still holds the display, the initrd splash
//! readies the console the kernel will bring back:
//!
//! 1. The foreground console's palette takes the theme's canvas and text
//!    colours, its cursor is hidden and it is cleared, as at the greetd
//!    handoff ([`crate::splash::greeter`]). Anything that redraws the console
//!    later, a kernel error line or a font load, draws on the canvas.
//! 2. The last frame is copied into the console's framebuffer
//!    ([`fairing_render::leave_frame`]), after the clear, so the console
//!    shows the splash itself, logo and bar, until stage 2 draws over it.
//!
//! Nothing runs across switch-root: the process still exits, and the stage-2
//! splash takes the display as it always has. This happens only when the
//! output is DRM and the real root is mounted at `/sysroot`; an initrd splash
//! stopped for emergency mode before then leaves a plain console, so the
//! emergency shell is never drawn over a picture. One that starts later, with
//! the root mounted, finds [`HELD_MARKER`] in the runtime directory, and the
//! NixOS module resets the console before the shell starts.

use std::io;
use std::path::{Path, PathBuf};

use fairing_render::{Frame, RenderError};
use fairing_theme::Rgb;

use crate::splash::greeter;

/// The foreground virtual console, whichever it is.
pub const FOREGROUND_CONSOLE: &str = "/dev/tty0";
/// Where the initrd mounts the real root.
pub const SYSROOT: &str = "/sysroot";
/// File name, under the runtime directory, of the mark that the frame was left
/// on the console. An initrd emergency or rescue shell started after it finds
/// the console showing the splash; the NixOS module resets the console first
/// when the mark exists (FRN-SRS-112).
pub const HELD_MARKER: &str = "held";

/// What the initrd splash readies at switch-root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldPaths {
    /// The console the kernel brings back: [`FOREGROUND_CONSOLE`].
    pub console: PathBuf,
    /// The console framebuffer's sysfs directory.
    pub fb_sysfs: PathBuf,
    /// The console framebuffer's device.
    pub fb_device: PathBuf,
    /// The real root's mount point: [`SYSROOT`].
    pub sysroot: PathBuf,
}

impl HoldPaths {
    /// The paths on a booting system.
    #[must_use]
    pub fn system() -> Self {
        Self {
            console: PathBuf::from(FOREGROUND_CONSOLE),
            fb_sysfs: PathBuf::from(fairing_render::FBDEV_SYSFS),
            fb_device: PathBuf::from(fairing_render::FBDEV_DEVICE),
            sysroot: PathBuf::from(SYSROOT),
        }
    }
}

/// What went wrong, step by step; either may fail while the other holds.
#[derive(Debug, Default)]
pub struct Held {
    /// Readying the console's palette and clearing it.
    pub console: Option<io::Error>,
    /// Copying the frame into the console's framebuffer.
    pub frame: Option<RenderError>,
}

/// Whether `path` is a mount point: it lies on another device than its parent.
/// A path that cannot be read is not one.
#[must_use]
pub fn is_mount_point(path: &Path) -> bool {
    let device = |path: &Path| rustix::fs::stat(path).ok().map(|stat| stat.st_dev);
    match (device(path), device(&path.join(".."))) {
        (Some(own), Some(parent)) => own != parent,
        _ => false,
    }
}

/// Readies the console with the theme's colours, then leaves `frame` on it.
/// The clear comes first, since it paints the same buffer the frame goes to.
///
/// Implements: FRN-SRS-110
pub fn hold(paths: &HoldPaths, frame: &Frame, canvas: Rgb, text: Rgb) -> Held {
    Held {
        console: greeter::prepare(&paths.console, canvas, text).err(),
        frame: fairing_render::leave_frame(&paths.fb_sysfs, &paths.fb_device, frame).err(),
    }
}

#[cfg(test)]
mod tests {
    use fairing_render::{PixelFormat, Size};
    use tempfile::TempDir;

    use super::*;

    fn paths(dir: &Path) -> HoldPaths {
        HoldPaths {
            console: dir.join("tty0"),
            fb_sysfs: dir.join("fb0-sysfs"),
            fb_device: dir.join("fb0"),
            sysroot: dir.join("sysroot"),
        }
    }

    /// A DRM console framebuffer of 2x1 pixels, stride 8, filled with 0x5A.
    fn drm_console(paths: &HoldPaths) {
        let sysfs = &paths.fb_sysfs;
        std::fs::create_dir_all(sysfs).unwrap_or_else(|e| panic!("{e}"));
        for (name, value) in [
            ("virtual_size", "2,1"),
            ("bits_per_pixel", "32"),
            ("stride", "8"),
            ("name", "simpledrmdrmfb"),
        ] {
            std::fs::write(sysfs.join(name), format!("{value}\n"))
                .unwrap_or_else(|e| panic!("{e}"));
        }
        std::fs::write(&paths.fb_device, [0x5A_u8; 8]).unwrap_or_else(|e| panic!("{e}"));
    }

    fn frame() -> Frame {
        let size = Size::new(2, 1).unwrap_or_else(|e| panic!("{e}"));
        Frame::new(size, PixelFormat::Xrgb8888).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn the_system_paths_are_the_foreground_console_and_fb0() {
        let system = HoldPaths::system();
        assert_eq!(system.console, Path::new("/dev/tty0"));
        assert_eq!(system.fb_sysfs, Path::new("/sys/class/graphics/fb0"));
        assert_eq!(system.fb_device, Path::new("/dev/fb0"));
        assert_eq!(system.sysroot, Path::new("/sysroot"));
    }

    #[test]
    fn the_console_is_readied_and_the_frame_left_on_it() {
        // Verifies: FRN-SRS-110
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let paths = paths(dir.path());
        drm_console(&paths);
        std::fs::write(&paths.console, b"").unwrap_or_else(|e| panic!("{e}"));
        let (canvas, text) = (Rgb::new(0x00, 0x0b, 0x1e), Rgb::new(0xd0, 0xd8, 0xe8));

        let held = hold(&paths, &frame(), canvas, text);
        assert!(held.console.is_none(), "{:?}", held.console);
        assert!(held.frame.is_none(), "{:?}", held.frame);
        assert_eq!(
            std::fs::read_to_string(&paths.console).unwrap_or_default(),
            greeter::sequence(canvas, text)
        );
        // A fresh frame is all zeros, over the console's 0x5A.
        assert_eq!(
            std::fs::read(&paths.fb_device).unwrap_or_default(),
            [0_u8; 8]
        );
    }

    #[test]
    fn each_step_fails_on_its_own() {
        // Verifies: FRN-SRS-110
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let paths = paths(dir.path());
        let colour = Rgb::new(1, 2, 3);

        // No console and no framebuffer: both reported, neither created.
        let held = hold(&paths, &frame(), colour, colour);
        assert!(held.console.is_some() && held.frame.is_some());
        assert!(!paths.console.exists() && !paths.fb_device.exists());

        // The frame is still left when the console cannot be readied.
        drm_console(&paths);
        let held = hold(&paths, &frame(), colour, colour);
        assert!(held.console.is_some() && held.frame.is_none());

        // And the console is still readied when the frame cannot be left.
        std::fs::write(&paths.console, b"").unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(paths.fb_sysfs.join("name"), "EFI VGA\n").unwrap_or_else(|e| panic!("{e}"));
        let held = hold(&paths, &frame(), colour, colour);
        assert!(held.console.is_none() && held.frame.is_some());
    }

    #[test]
    fn a_plain_directory_is_no_mount_point() {
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let sysroot = dir.path().join("sysroot");
        std::fs::create_dir(&sysroot).unwrap_or_else(|e| panic!("{e}"));
        assert!(!is_mount_point(&sysroot));
        assert!(!is_mount_point(&dir.path().join("absent")));
        // procfs is its own file system wherever it is mounted.
        if Path::new("/proc/self").exists() {
            assert!(is_mount_point(Path::new("/proc")));
        }
    }
}
