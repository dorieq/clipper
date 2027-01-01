//! Автозапуск при входе в Windows: запись в разделе реестра Run текущего
//! пользователя. Прав администратора не требует.

use windows::core::{w, Result, HSTRING, PCWSTR};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const NAME: PCWSTR = w!("clipper");

pub fn enabled() -> bool {
    unsafe { RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, NAME, RRF_RT_REG_SZ, None, None, None).is_ok() }
}

pub fn set(on: bool) -> Result<()> {
    unsafe {
        if !on {
            return RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, NAME).ok();
        }
        let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
        let command = HSTRING::from(format!("\"{exe}\""));
        let bytes = (command.len() as u32 + 1) * 2;
        RegSetKeyValueW(HKEY_CURRENT_USER, RUN_KEY, NAME, REG_SZ.0, Some(command.as_ptr() as *const _), bytes).ok()
    }
}
