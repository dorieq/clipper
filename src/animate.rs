//! Отладочное окно, которое перерисовывается на каждом обновлении монитора
//! (`clipper --animate N`). Нужно, чтобы проверять частоту захвата без игры.

use windows::core::{w, Result};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, FillRect, GetDC, ReleaseDC};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    DefWindowProcW(window, message, wparam, lparam)
}

pub fn run(seconds: u64) -> Result<()> {
    unsafe {
        let module = GetModuleHandleW(None)?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            lpszClassName: w!("clipper-animate"),
            ..Default::default()
        });
        // Маленькое окно поверх остальных, не забирающее фокус.
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("clipper-animate"),
            w!("clipper: проверка частоты"),
            WS_POPUP | WS_VISIBLE,
            40,
            40,
            160,
            160,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        let started = std::time::Instant::now();
        let rect = RECT { left: 0, top: 0, right: 160, bottom: 160 };
        let (mut frames, mut shade) = (0u64, 0u32);
        while started.elapsed().as_secs() < seconds {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
            shade = (shade + 8) % 256;
            let dc = GetDC(Some(window));
            let brush = CreateSolidBrush(COLORREF(shade | shade << 8 | 0x0040_0000));
            FillRect(dc, &rect, brush);
            let _ = DeleteObject(brush.into());
            ReleaseDC(Some(window), dc);
            frames += 1;
            // Ждём следующего обновления экрана.
            let _ = DwmFlush();
        }
        println!("окно перерисовано {frames} раз за {seconds} с ({:.0} раз/с)", frames as f64 / seconds as f64);
        let _ = DestroyWindow(window);
        Ok(())
    }
}
