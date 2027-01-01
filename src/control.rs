//! Управление работающей программой: команды из другого запуска
//! (`clipper --save`, `clipper --stop`), Ctrl+C и разбор сочетания клавиш.
//! Сам хоткей и иконка живут в `tray`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::Sender;

use windows::core::{w, Result, BOOL, PCWSTR};
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Console::SetConsoleCtrlHandler;
use windows::Win32::System::Threading::{
    CreateEventW, OpenEventW, SetEvent, WaitForMultipleObjects, EVENT_MODIFY_STATE, INFINITE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
};

pub enum Event {
    /// Пришёл новый кадр.
    Frame,
    /// Сохранить клип.
    Save,
    /// Завершить работу.
    Quit,
}

const SAVE_EVENT: PCWSTR = w!("Local\\clipper-save");
const STOP_EVENT: PCWSTR = w!("Local\\clipper-stop");

/// Событие остановки для обработчика Ctrl+C.
static STOP_HANDLE: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn on_ctrl_c(_kind: u32) -> BOOL {
    let handle = STOP_HANDLE.load(Ordering::Relaxed);
    if handle != 0 {
        let _ = SetEvent(HANDLE(handle as *mut _));
    }
    BOOL(1)
}

pub struct Hotkey {
    pub modifiers: HOT_KEY_MODIFIERS,
    pub key: u32,
    pub text: String,
}

/// Разбирает запись вида `ctrl+alt+f9` или `alt+s`.
pub fn parse_hotkey(text: &str) -> Option<Hotkey> {
    let mut modifiers = HOT_KEY_MODIFIERS(0);
    let mut key = None;
    for part in text.to_lowercase().split('+') {
        match part.trim() {
            "ctrl" | "control" => modifiers |= MOD_CONTROL,
            "alt" => modifiers |= MOD_ALT,
            "shift" => modifiers |= MOD_SHIFT,
            "win" => modifiers |= MOD_WIN,
            other => {
                let code = if let Some(n) = other.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
                    if !(1..=24).contains(&n) {
                        return None;
                    }
                    0x70 + n - 1 // VK_F1..VK_F24
                } else if other.len() == 1 && other.as_bytes()[0].is_ascii_alphanumeric() {
                    other.as_bytes()[0].to_ascii_uppercase() as u32
                } else {
                    return None;
                };
                if key.replace(code).is_some() {
                    return None;
                }
            }
        }
    }
    Some(Hotkey { modifiers, key: key?, text: text.to_lowercase() })
}

/// Запускает приём команд от другого запуска программы и обработку Ctrl+C.
/// Возвращает `false`, если программа уже работает.
pub fn start(tx: Sender<Event>) -> Result<bool> {
    unsafe {
        let save = CreateEventW(None, false, false, SAVE_EVENT)?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Ok(false);
        }
        let stop = CreateEventW(None, false, false, STOP_EVENT)?;
        STOP_HANDLE.store(stop.0 as usize, Ordering::Relaxed);
        // Без консоли обработчик поставить нельзя, и это не ошибка.
        let _ = SetConsoleCtrlHandler(Some(on_ctrl_c), true);

        let handles = [save.0 as usize, stop.0 as usize];
        std::thread::spawn(move || loop {
            let handles = [HANDLE(handles[0] as *mut _), HANDLE(handles[1] as *mut _)];
            let which = WaitForMultipleObjects(&handles, false, INFINITE).0;
            let event = if which == 0 { Event::Save } else { Event::Quit };
            let quit = matches!(event, Event::Quit);
            if tx.send(event).is_err() || quit {
                break;
            }
        });
        Ok(true)
    }
}

/// Передаёт команду уже работающей программе. `false`, если она не запущена.
fn signal(name: PCWSTR) -> bool {
    unsafe {
        match OpenEventW(EVENT_MODIFY_STATE, false, name) {
            Ok(handle) => SetEvent(handle).is_ok(),
            Err(_) => false,
        }
    }
}

pub fn request_save() -> bool {
    signal(SAVE_EVENT)
}

pub fn request_stop() -> bool {
    signal(STOP_EVENT)
}
