//! Иконка в области уведомлений, её меню, хоткей и уведомления.
//!
//! Всё это живёт в одном потоке со скрытым окном: Windows присылает ему
//! сообщения о щелчках по иконке, выборе пунктов меню и нажатии хоткея.

use std::cell::RefCell;
use std::sync::mpsc::{self, Sender};
use std::sync::Mutex;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, MOD_NOREPEAT};
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO,
    NIIF_NOSOUND, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::autostart;
use crate::control::{Event, Hotkey};

const WM_TRAY: u32 = WM_APP + 1;
const WM_NOTIFY_TEXT: u32 = WM_APP + 2;
const CLASS: PCWSTR = w!("clipper-tray");

const CMD_SAVE: usize = 1;
const CMD_FOLDER: usize = 2;
const CMD_SETTINGS: usize = 3;
const CMD_AUTOSTART: usize = 4;
const CMD_EXIT: usize = 5;
const CMD_EDIT: usize = 6;
/// Щелчок по всплывающему уведомлению (NIN_BALLOONUSERCLICK).
const BALLOON_CLICK: u32 = 0x405;

/// Что показать в иконке и куда вести пункты меню.
pub struct Info {
    pub tooltip: String,
    pub hotkey_text: String,
    pub clips_dir: String,
    pub settings_path: String,
}

struct State {
    events: Sender<Event>,
    info: Info,
    icon: HICON,
    taskbar_created: u32,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Текст очередного уведомления: заголовок и сообщение.
static PENDING: Mutex<Option<(String, String)>> = Mutex::new(None);
/// Клип, о котором говорит последнее уведомление: по щелчку он откроется в окне обрезки.
static BALLOON_CLIP: Mutex<Option<String>> = Mutex::new(None);

/// Короткий тихий сигнал «клип сохраняется». В игре на весь экран Windows
/// прячет уведомления, и без звука непонятно, сработало ли нажатие.
pub fn play_saved_sound() {
    use std::sync::OnceLock;
    use windows::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
    static WAVE: OnceLock<Vec<u8>> = OnceLock::new();
    let wave = WAVE.get_or_init(|| {
        // Два коротких тона вверх: 44,1 кГц, 16 бит, моно.
        const RATE: u32 = 44_100;
        let mut samples: Vec<i16> = Vec::new();
        for (frequency, length) in [(880.0f32, 0.07f32), (1320.0, 0.11)] {
            let count = (RATE as f32 * length) as usize;
            for i in 0..count {
                let t = i as f32 / RATE as f32;
                // Плавное начало и затухание, чтобы не было щелчков.
                let envelope = (i as f32 / 200.0).min(1.0) * (1.0 - i as f32 / count as f32);
                samples.push(((t * frequency * std::f32::consts::TAU).sin() * envelope * 0.18 * 32767.0) as i16);
            }
        }
        let data = samples.len() as u32 * 2;
        let mut wave = Vec::with_capacity(44 + data as usize);
        wave.extend_from_slice(b"RIFF");
        wave.extend_from_slice(&(36 + data).to_le_bytes());
        wave.extend_from_slice(b"WAVEfmt ");
        wave.extend_from_slice(&16u32.to_le_bytes());
        wave.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wave.extend_from_slice(&1u16.to_le_bytes()); // моно
        wave.extend_from_slice(&RATE.to_le_bytes());
        wave.extend_from_slice(&(RATE * 2).to_le_bytes());
        wave.extend_from_slice(&2u16.to_le_bytes());
        wave.extend_from_slice(&16u16.to_le_bytes());
        wave.extend_from_slice(b"data");
        wave.extend_from_slice(&data.to_le_bytes());
        wave.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
        wave
    });
    unsafe {
        let _ = PlaySoundW(PCWSTR(wave.as_ptr() as *const u16), None, SND_MEMORY | SND_ASYNC | SND_NODEFAULT);
    }
}

/// Открывает окно обрезки отдельным процессом: его память не ложится на буфер.
fn open_editor(clip: Option<&str>, clips_dir: &str) {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut command = std::process::Command::new(exe);
    command.arg("--edit");
    if let Some(clip) = clip {
        command.arg(clip);
    }
    if let Err(e) = command.arg("--dir").arg(clips_dir).spawn() {
        eprintln!("не удалось открыть окно обрезки: {e}");
    }
}

#[derive(Clone, Copy)]
pub struct Tray {
    window: isize,
    pub hotkey_registered: bool,
    pub icon_shown: bool,
}

impl Tray {
    /// Показывает всплывающее уведомление у иконки. Если оно о сохранённом
    /// клипе, щелчок по нему откроет этот клип в окне обрезки.
    pub fn notify(&self, title: &str, text: &str, clip: Option<&str>) {
        *BALLOON_CLIP.lock().unwrap() = clip.map(str::to_string);
        *PENDING.lock().unwrap() = Some((title.to_string(), text.to_string()));
        unsafe {
            let _ = PostMessageW(Some(HWND(self.window as *mut _)), WM_NOTIFY_TEXT, WPARAM(0), LPARAM(0));
        }
    }

    /// Убирает иконку и завершает поток трея.
    pub fn close(&self) {
        unsafe {
            let _ = PostMessageW(Some(HWND(self.window as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Запускает поток трея. Возвращает `None`, если окно создать не удалось.
pub fn start(events: Sender<Event>, hotkey: Hotkey, info: Info) -> Option<(Tray, std::thread::JoinHandle<()>)> {
    let (ready_tx, ready_rx) = mpsc::channel();
    let thread = std::thread::spawn(move || unsafe {
        let Ok(module) = GetModuleHandleW(None) else { return };
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        // Окно никогда не показывается: оно нужно только для сообщений.
        let Ok(window) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS,
            w!("clipper"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module.into()),
            None,
        ) else {
            return;
        };

        let icon = make_icon();
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        let hotkey_registered =
            RegisterHotKey(Some(window), 1, hotkey.modifiers | MOD_NOREPEAT, hotkey.key).is_ok();
        STATE.with(|s| *s.borrow_mut() = Some(State { events, info, icon, taskbar_created }));
        let icon_shown = add_icon(window);
        let _ = ready_tx.send(Tray { window: window.0 as isize, hotkey_registered, icon_shown });

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        STATE.with(|s| *s.borrow_mut() = None);
        let _ = DestroyIcon(icon);
    });
    ready_rx.recv().ok().map(|tray| (tray, thread))
}

/// Рисует иконку: красный круг на прозрачном фоне.
unsafe fn make_icon() -> HICON {
    const SIZE: i32 = 32;
    let mut pixels = vec![0u32; (SIZE * SIZE) as usize];
    let center = (SIZE as f32 - 1.0) / 2.0;
    for y in 0..SIZE {
        for x in 0..SIZE {
            let distance = ((x as f32 - center).powi(2) + (y as f32 - center).powi(2)).sqrt();
            // Плавный край шириной в один пиксель.
            let alpha = (13.0 - distance).clamp(0.0, 1.0);
            let channel = |value: f32| (value * alpha) as u32; // цвет умножен на прозрачность
            pixels[(y * SIZE + x) as usize] =
                ((alpha * 255.0) as u32) << 24 | channel(232.0) << 16 | channel(64.0) << 8 | channel(56.0);
        }
    }
    let color = CreateBitmap(SIZE, SIZE, 1, 32, Some(pixels.as_ptr() as *const _));
    let mask = CreateBitmap(SIZE, SIZE, 1, 1, None);
    let info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
    let icon = CreateIconIndirect(&info).unwrap_or_default();
    let _ = DeleteObject(color.into());
    let _ = DeleteObject(mask.into());
    icon
}

fn copy_text(target: &mut [u16], text: &str) {
    let wide: Vec<u16> = text.encode_utf16().take(target.len() - 1).collect();
    target[..wide.len()].copy_from_slice(&wide);
    target[wide.len()] = 0;
}

unsafe fn icon_data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        ..Default::default()
    }
}

unsafe fn add_icon(window: HWND) -> bool {
    STATE.with(|s| {
        let state = s.borrow();
        let Some(state) = state.as_ref() else { return false };
        let mut data = icon_data(window);
        data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        data.uCallbackMessage = WM_TRAY;
        data.hIcon = state.icon;
        copy_text(&mut data.szTip, &state.info.tooltip);
        Shell_NotifyIconW(NIM_ADD, &data).as_bool()
    })
}

unsafe fn show_menu(window: HWND) {
    let Ok(menu) = CreatePopupMenu() else { return };
    let (save_label, autostart_on) = STATE.with(|s| {
        let state = s.borrow();
        let hotkey = state.as_ref().map(|s| s.info.hotkey_text.clone()).unwrap_or_default();
        (format!("Сохранить клип\t{hotkey}"), autostart::enabled())
    });
    let item = |flags: MENU_ITEM_FLAGS, id: usize, text: &str| {
        let _ = AppendMenuW(menu, flags, id, &HSTRING::from(text));
    };
    item(MF_STRING, CMD_SAVE, &save_label);
    item(MF_STRING, CMD_EDIT, "Обрезать последний клип");
    item(MF_STRING, CMD_FOLDER, "Открыть папку с клипами");
    item(MF_SEPARATOR, 0, "");
    item(MF_STRING, CMD_SETTINGS, "Настройки (файл)");
    item(
        if autostart_on { MF_STRING | MF_CHECKED } else { MF_STRING },
        CMD_AUTOSTART,
        "Запускать при входе в Windows",
    );
    item(MF_SEPARATOR, 0, "");
    item(MF_STRING, CMD_EXIT, "Выход");

    let mut point = POINT::default();
    let _ = GetCursorPos(&mut point);
    // Без этого меню не закрывается по щелчку мимо него.
    let _ = SetForegroundWindow(window);
    let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, point.x, point.y, None, window, None);
    let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

unsafe fn run_command(command: usize) {
    STATE.with(|s| {
        let state = s.borrow();
        let Some(state) = state.as_ref() else { return };
        match command {
            CMD_SAVE => {
                let _ = state.events.send(Event::Save);
            }
            CMD_EDIT => open_editor(None, &state.info.clips_dir),
            CMD_FOLDER => {
                let _ = std::fs::create_dir_all(&state.info.clips_dir);
                ShellExecuteW(None, w!("open"), &HSTRING::from(&state.info.clips_dir), None, None, SW_SHOWNORMAL);
            }
            CMD_SETTINGS => {
                ShellExecuteW(
                    None,
                    w!("open"),
                    w!("notepad.exe"),
                    &HSTRING::from(format!("\"{}\"", state.info.settings_path)),
                    None,
                    SW_SHOWNORMAL,
                );
            }
            CMD_AUTOSTART => {
                if let Err(e) = autostart::set(!autostart::enabled()) {
                    eprintln!("не удалось изменить автозапуск: {e}");
                }
            }
            CMD_EXIT => {
                let _ = state.events.send(Event::Quit);
            }
            _ => {}
        }
    });
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let taskbar_created = STATE.with(|s| s.borrow().as_ref().map(|s| s.taskbar_created).unwrap_or(0));
    match message {
        WM_HOTKEY => run_command(CMD_SAVE),
        WM_TRAY => {
            let mouse = lparam.0 as u32 & 0xffff;
            if mouse == WM_RBUTTONUP || mouse == WM_LBUTTONUP {
                show_menu(window);
            } else if mouse == BALLOON_CLICK {
                let clip = BALLOON_CLIP.lock().unwrap().clone();
                let dir = STATE.with(|s| s.borrow().as_ref().map(|s| s.info.clips_dir.clone()));
                if let (Some(clip), Some(dir)) = (clip, dir) {
                    open_editor(Some(&clip), &dir);
                }
            }
        }
        WM_COMMAND => run_command(wparam.0 & 0xffff),
        WM_NOTIFY_TEXT => {
            if let Some((title, text)) = PENDING.lock().unwrap().take() {
                let mut data = icon_data(window);
                data.uFlags = NIF_INFO;
                data.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND;
                copy_text(&mut data.szInfoTitle, &title);
                copy_text(&mut data.szInfo, &text);
                let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
            }
        }
        WM_DESTROY => {
            let _ = Shell_NotifyIconW(NIM_DELETE, &icon_data(window));
            PostQuitMessage(0);
        }
        // Проводник перезапустился: иконку надо добавить заново.
        m if m == taskbar_created && m != 0 => {
            add_icon(window);
        }
        _ => return DefWindowProcW(window, message, wparam, lparam),
    }
    LRESULT(0)
}
