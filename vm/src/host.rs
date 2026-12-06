//! The host's pointer and keys, beyond what GPUI offers: hiding the cursor over the guest
//! screen, confining it there while captured, showing the guest's own pointer image as the
//! host cursor, and telling the right Control key (the host key, as in VirtualBox) from the
//! left one.

/// A pointer image: premultiplied BGRA pixels, `width` x `height`, and its hotspot.
pub struct PointerImage<'a> {
    pub width: u32,
    pub height: u32,
    pub hotspot: (u32, u32),
    pub pixels: &'a [u8],
}

#[cfg(windows)]
mod imp {
    use std::cell::Cell;

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, CreateBitmap, DeleteObject};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_RCONTROL};
    use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        ClipCursor, CreateIconIndirect, DestroyCursor, GetForegroundWindow, HCURSOR, HTCLIENT,
        ICONINFO, SetCursor, SetCursorPos, ShowCursor, WM_SETCURSOR,
    };

    use super::PointerImage;

    thread_local! {
        /// The guest's pointer as a Windows cursor (null while the guest hides it), and
        /// whether it shows now. Read by the window procedure, on the window's thread.
        static GUEST: Cell<(bool, HCURSOR)> = const { Cell::new((false, std::ptr::null_mut())) };
    }

    /// Runs before GPUI's window procedure: over the guest screen, Windows draws the guest's
    /// pointer itself, so it follows the mouse with no round trip through the guest.
    unsafe extern "system" fn set_cursor(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        if message == WM_SETCURSOR && (lparam & 0xFFFF) as u32 == HTCLIENT {
            let (shown, cursor) = GUEST.get();
            if shown {
                // SAFETY: a cursor we made, or null, which hides the pointer.
                unsafe { SetCursor(cursor) };
                return 1;
            }
        }
        // SAFETY: the next procedure in the chain, with the message as received.
        unsafe { DefSubclassProc(window, message, wparam, lparam) }
    }

    /// A Windows cursor from `image`; Windows wants straight alpha.
    fn make_cursor(image: &PointerImage) -> HCURSOR {
        let mut pixels = image.pixels.to_vec();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            let alpha = u32::from(pixel[3]);
            if alpha != 0 && alpha != 255 {
                for channel in &mut pixel[..3] {
                    *channel = (u32::from(*channel) * 255 / alpha).min(255) as u8;
                }
            }
        }
        let (width, height) = (image.width as i32, image.height as i32);
        // Monochrome rows are padded to 16 bits. All ones: the screen shows through where the
        // color bitmap is transparent, even on the legacy path.
        let mask_bits = vec![0xFFu8; image.width.div_ceil(16) as usize * 2 * image.height as usize];
        // SAFETY: both buffers hold the sizes given; the bitmaps are freed once copied into
        // the cursor.
        unsafe {
            let mask = CreateBitmap(width, height, 1, 1, mask_bits.as_ptr().cast());
            let color = CreateBitmap(width, height, 1, 32, pixels.as_ptr().cast());
            let info = ICONINFO {
                fIcon: 0,
                xHotspot: image.hotspot.0,
                yHotspot: image.hotspot.1,
                hbmMask: mask,
                hbmColor: color,
            };
            let cursor = CreateIconIndirect(&info);
            DeleteObject(mask);
            DeleteObject(color);
            cursor
        }
    }

    /// The host cursor as the machine window changes it; everything is undone on drop.
    #[derive(Default)]
    pub struct HostCursor {
        hidden: bool,
        confined: bool,
    }

    impl HostCursor {
        /// Lets the window show the guest's pointer (`show_guest`). `window` is the machine
        /// window's handle.
        pub fn attach(&mut self, window: isize) {
            // SAFETY: a live window of this thread; the procedure is a plain function.
            unsafe { SetWindowSubclass(window as HWND, Some(set_cursor), 1, 0) };
        }

        /// The guest's new pointer image; none hides the pointer.
        pub fn set_guest_image(&mut self, image: Option<PointerImage>) {
            let cursor = image.map_or(std::ptr::null_mut(), |image| make_cursor(&image));
            let (shown, old) = GUEST.get();
            GUEST.set((shown, cursor));
            // SAFETY: plain calls; the old cursor is no longer handed out.
            unsafe {
                if shown {
                    SetCursor(cursor);
                }
                if !old.is_null() {
                    DestroyCursor(old);
                }
            }
        }

        /// Whether the guest's pointer shows over the window instead of the host's.
        pub fn show_guest(&mut self, shown: bool) {
            let (was, cursor) = GUEST.get();
            if was != shown {
                GUEST.set((shown, cursor));
                if shown {
                    // SAFETY: plain call; the mouse may not move before the next one.
                    unsafe { SetCursor(cursor) };
                }
            }
        }

        /// Hides the cursor over this application's windows (Windows counts hides and shows).
        pub fn hide(&mut self) {
            if !self.hidden {
                // SAFETY: plain call; balanced by `show`.
                unsafe { ShowCursor(0) };
                self.hidden = true;
            }
        }

        pub fn show(&mut self) {
            if self.hidden {
                // SAFETY: plain call; balances `hide`.
                unsafe { ShowCursor(1) };
                self.hidden = false;
            }
        }

        /// Confines the cursor to `area` (left, top, width, height in window pixels) of the
        /// window in front, the one just clicked. Returns the area's center on the screen, and
        /// the same point in window pixels: exactly where the cursor lands when moved there.
        pub fn confine(
            &mut self,
            area: (f32, f32, f32, f32),
            scale: f32,
        ) -> Option<((i32, i32), (f32, f32))> {
            // SAFETY: plain calls with valid out-pointers.
            unsafe {
                let window: HWND = GetForegroundWindow();
                if window.is_null() {
                    return None;
                }
                let mut origin = POINT { x: 0, y: 0 };
                ClientToScreen(window, &mut origin);
                let (left, top, width, height) = area;
                let rect = RECT {
                    left: origin.x + (left * scale) as i32,
                    top: origin.y + (top * scale) as i32,
                    right: origin.x + ((left + width) * scale) as i32,
                    bottom: origin.y + ((top + height) * scale) as i32,
                };
                ClipCursor(&rect);
                self.confined = true;
                let center = ((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2);
                let in_window = (
                    (center.0 - origin.x) as f32 / scale,
                    (center.1 - origin.y) as f32 / scale,
                );
                Some((center, in_window))
            }
        }

        pub fn release(&mut self) {
            if self.confined {
                // SAFETY: a null rectangle frees the cursor.
                unsafe { ClipCursor(std::ptr::null()) };
                self.confined = false;
            }
        }

        pub fn move_to(&self, (x, y): (i32, i32)) {
            // SAFETY: plain call.
            unsafe { SetCursorPos(x, y) };
        }
    }

    impl Drop for HostCursor {
        fn drop(&mut self) {
            self.release();
            self.show();
            self.show_guest(false);
            self.set_guest_image(None);
        }
    }

    /// Whether the right Control key is down: GPUI reports Control without its side.
    pub fn right_control_down() -> bool {
        // SAFETY: plain call; the high bit is "down now".
        (unsafe { GetAsyncKeyState(i32::from(VK_RCONTROL)) } as u16) & 0x8000 != 0
    }

    /// The refresh rate in Hz of the monitor showing most of `window`, or of the main
    /// monitor when there is no window yet.
    pub fn refresh_rate(window: Option<isize>) -> Option<u32> {
        use windows_sys::Win32::Graphics::Gdi::{
            DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST,
            MONITORINFOEXW, MonitorFromWindow,
        };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: a live window handle of this process; the info's size is set, and a
        // MONITORINFOEXW starts with the MONITORINFO the call fills.
        let device = window.and_then(|window| unsafe {
            let monitor = MonitorFromWindow(window as HWND, MONITOR_DEFAULTTONEAREST);
            (!monitor.is_null() && GetMonitorInfoW(monitor, (&raw mut info).cast()) != 0).then_some(info.szDevice)
        });
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let name = device.as_ref().map_or(std::ptr::null(), |device| device.as_ptr());
        // SAFETY: a DEVMODEW with its size set, and a null-terminated device name or null
        // (the main display).
        let found = unsafe { EnumDisplaySettingsW(name, ENUM_CURRENT_SETTINGS, &mut mode) };
        (found != 0 && mode.dmDisplayFrequency > 1).then_some(mode.dmDisplayFrequency)
    }

    /// Text lines Windows scrolls per wheel notch (3 unless the user changed it).
    pub fn wheel_lines() -> f32 {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SPI_GETWHEELSCROLLLINES, SystemParametersInfoW};
        let mut lines: u32 = 3;
        // SAFETY: the out-parameter is a u32, as this setting expects.
        let ok = unsafe { SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, 0, (&raw mut lines).cast(), 0) };
        if ok != 0 && (1..=100).contains(&lines) { lines as f32 } else { 3.0 }
    }
}

#[cfg(not(windows))]
mod imp {
    #[derive(Default)]
    pub struct HostCursor;

    impl HostCursor {
        pub fn attach(&mut self, _: isize) {}
        pub fn set_guest_image(&mut self, _: Option<super::PointerImage>) {}
        pub fn show_guest(&mut self, _: bool) {}
        pub fn hide(&mut self) {}
        pub fn show(&mut self) {}
        pub fn confine(&mut self, _: (f32, f32, f32, f32), _: f32) -> Option<((i32, i32), (f32, f32))> {
            None
        }
        pub fn release(&mut self) {}
        pub fn move_to(&self, _: (i32, i32)) {}
    }

    pub fn right_control_down() -> bool {
        false
    }

    pub fn refresh_rate(_: Option<isize>) -> Option<u32> {
        None
    }

    pub fn wheel_lines() -> f32 {
        3.0
    }
}

pub use imp::{HostCursor, refresh_rate, right_control_down, wheel_lines};
