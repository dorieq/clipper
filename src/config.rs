//! Файл настроек `clipper.toml` рядом с программой.
//!
//! Формат — строки `имя = значение` (подмножество TOML): числа, `true`/`false`
//! и строки в кавычках. Параметры командной строки сильнее файла.

use std::path::PathBuf;

/// Содержимое файла, который создаётся при первом запуске.
pub const TEMPLATE: &str = "\
# Настройки clipper. Изменения вступают в силу после перезапуска программы.
# Строка, начинающаяся с #, — закомментирована: действует значение по умолчанию.

# Сколько последних секунд держать в буфере. Память растёт вместе с этим числом.
buffer = 30

# Сочетание клавиш для сохранения клипа: ctrl, alt, shift, win и клавиша (f1–f24, буква, цифра).
hotkey = 'ctrl+alt+f9'

# Куда сохранять клипы. По умолчанию — папка «Видео\\clipper».
# dir = 'D:\\Клипы'

# Битрейт видео в Мбит/с и частота кадров.
bitrate = 20
fps = 60

# Кодек: 'h264', 'hevc' или 'av1'. H.264 играет везде. HEVC и AV1 дают то же качество
# при меньшем битрейте (AV1 — примерно на 40% меньше), но сами битрейт не снижают:
# чтобы буфер занимал меньше памяти, вместе с кодеком уменьшите bitrate.
# AV1 есть на видеокартах NVIDIA RTX 40 и новее.
codec = 'h264'

# Записывать звук игры (audio) и микрофон (mic).
audio = true
mic = true

# true — микрофон и игра сведены в одну дорожку: голос слышен в любом плеере и мессенджере.
# false — микрофон отдельной второй дорожкой: удобно для монтажа, но многие плееры её не играют.
mix = true

# Показывать уведомление, когда клип сохранён.
notify = true

# Подавать тихий звуковой сигнал при сохранении. В игре на весь экран Windows
# прячет уведомления, и сигнал — единственный способ понять, что нажатие сработало.
sound = true
";

pub fn path() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("clipper.exe"));
    exe.with_file_name("clipper.toml")
}

/// Читает файл настроек; при первом запуске создаёт его с пояснениями.
/// Возвращает пары (имя, значение) и список непонятных строк.
pub fn load() -> (Vec<(String, String)>, Vec<String>) {
    let path = path();
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text),
        Err(_) => {
            let _ = std::fs::write(&path, TEMPLATE);
            parse(TEMPLATE)
        }
    }
}

pub fn parse(text: &str) -> (Vec<(String, String)>, Vec<String>) {
    let mut settings = Vec::new();
    let mut problems = Vec::new();
    for (number, raw) in text.lines().enumerate() {
        let line = raw.trim().trim_start_matches('\u{feff}');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            problems.push(format!("строка {}: нет знака «=»", number + 1));
            continue;
        };
        match unquote(value.trim()) {
            Some(value) => settings.push((key.trim().to_lowercase(), value)),
            None => problems.push(format!("строка {}: не закрыта кавычка", number + 1)),
        }
    }
    (settings, problems)
}

/// Снимает кавычки и отбрасывает комментарий в конце строки.
fn unquote(value: &str) -> Option<String> {
    for quote in ['\'', '"'] {
        if let Some(rest) = value.strip_prefix(quote) {
            return rest.find(quote).map(|end| rest[..end].to_string());
        }
    }
    Some(value.split('#').next().unwrap_or("").trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get<'a>(settings: &'a [(String, String)], key: &str) -> Option<&'a str> {
        settings.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn template_is_valid_and_has_defaults() {
        let (settings, problems) = parse(TEMPLATE);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(get(&settings, "buffer"), Some("30"));
        assert_eq!(get(&settings, "hotkey"), Some("ctrl+alt+f9"));
        assert_eq!(get(&settings, "mic"), Some("true"));
        // Закомментированная папка не действует.
        assert_eq!(get(&settings, "dir"), None);
    }

    #[test]
    fn values_with_quotes_comments_and_spaces() {
        let text = "Buffer=15 # короче\n dir = 'D:\\Клипы # не комментарий' \ncodec = \"hevc\"\n\n";
        let (settings, problems) = parse(text);
        assert!(problems.is_empty());
        assert_eq!(get(&settings, "buffer"), Some("15"));
        assert_eq!(get(&settings, "dir"), Some("D:\\Клипы # не комментарий"));
        assert_eq!(get(&settings, "codec"), Some("hevc"));
    }

    #[test]
    fn broken_lines_are_reported_not_fatal() {
        let (settings, problems) = parse("buffer 30\nhotkey = 'alt+s\nfps = 30\n");
        assert_eq!(settings.len(), 1);
        assert_eq!(problems.len(), 2);
        assert!(problems[0].contains("строка 1"));
    }
}
