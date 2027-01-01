//! clipper — лёгкая запись клипов с экрана.
//!
//! Основной режим — буфер повтора: экран постоянно кодируется на видеокарте,
//! последние N секунд сжатого видео лежат в кольцевом буфере в памяти, а по
//! хоткею этот кусок записывается в MP4 без перекодирования.
//!
//! Цепочка: Windows Graphics Capture -> текстура D3D11 -> аппаратный кодер ->
//! кольцевой буфер -> MP4. Сырые кадры в оперативную память не копируются.
//!
//! С параметром `--out` программа просто пишет экран в файл (режим первого этапа).

// Без окна консоли: программа живёт в трее. При запуске из терминала вывод
// всё равно попадает в него (см. `attach_console`).
#![windows_subsystem = "windows"]

mod amfprobe;
mod animate;
mod audio;
mod bench;
mod autostart;
mod capture;
mod clicktest;
mod clip;
mod config;
mod control;
mod crash;
mod editor;
mod encode;
mod hwenc;
mod probe;
mod ring;
mod stats;
mod tray;
mod trim;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use windows::core::{w, Result, HSTRING};
use windows::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows::Win32::System::Console::{
    AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
use windows::Win32::Media::MediaFoundation::{MFShutdown, MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

use control::Event;

struct Args {
    fps: u32,
    bitrate_mbps: u32,
    codec: encode::Codec,
    /// Сколько последних секунд хранить в буфере.
    buffer_secs: u32,
    /// Как часто кодер ставит ключевой кадр, в секундах.
    keyframe_secs: u32,
    hotkey: String,
    /// Папка для клипов; по умолчанию «Видео\clipper» текущего пользователя.
    dir: Option<String>,
    /// Завершиться через столько секунд (в режиме буфера — для проверок).
    seconds: Option<u64>,
    /// Записывать системный звук и микрофон.
    audio: bool,
    mic: bool,
    /// Сводить микрофон и системный звук в одну дорожку.
    mix: bool,
    /// Показывать уведомление о сохранённом клипе.
    notify: bool,
    /// Подавать звуковой сигнал при сохранении клипа.
    sound: bool,
    /// Обрезка клипа: `Some(None)` — самый свежий клип в папке.
    edit: Option<Option<String>>,
    /// Границы куска в секундах: с ними обрезка идёт без окна.
    from: Option<f64>,
    to: Option<f64>,
    /// Окно обрезки без звука.
    mute: bool,
    /// Режим простой записи в файл.
    output: Option<String>,
    /// Размер кадра в файле (только режим записи в файл).
    size: Option<(u32, u32)>,
    /// Сбросить неиспользуемые страницы после прогрева (см. `stats::trim`).
    trim: bool,
    // Для отладки.
    diag: bool,
    adapter: Option<u32>,
    probe: bool,
    probe_amf: bool,
    /// Проиграть столько тестовых щелчков и выйти.
    click_test: Option<u32>,
    animate: Option<u64>,
    bench_load: Option<u64>,
    bench_steps: u32,
}

fn parse_args() -> Args {
    let mut a = Args {
        fps: 60,
        bitrate_mbps: 20,
        codec: encode::Codec::H264,
        buffer_secs: 30,
        keyframe_secs: 2,
        hotkey: "ctrl+alt+f9".to_string(),
        dir: None,
        seconds: None,
        audio: true,
        mic: true,
        mix: true,
        notify: true,
        sound: true,
        edit: None,
        from: None,
        to: None,
        mute: false,
        output: None,
        size: None,
        trim: true,
        diag: false,
        adapter: None,
        probe: false,
        probe_amf: false,
        click_test: None,
        animate: None,
        bench_load: None,
        bench_steps: 64,
    };
    // Сначала файл настроек, затем командная строка: она сильнее.
    let (settings, problems) = config::load();
    for problem in problems {
        eprintln!("clipper.toml, {problem}");
    }
    for (key, value) in settings {
        if !apply_setting(&mut a, &key, &value) {
            eprintln!("clipper.toml: не понимаю «{key} = {value}»");
        }
    }

    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let mut val = || it.next().unwrap_or_else(|| usage());
        match k.as_str() {
            "--save" => command(control::request_save(), "клип сохраняется"),
            "--stop" => command(control::request_stop(), "программа останавливается"),
            "--buffer" => a.buffer_secs = val().parse().unwrap_or_else(|_| usage()),
            "--hotkey" => a.hotkey = val(),
            "--dir" => a.dir = Some(val()),
            "--keyframe" => a.keyframe_secs = val().parse().unwrap_or_else(|_| usage()),
            "--seconds" => a.seconds = Some(val().parse().unwrap_or_else(|_| usage())),
            "--fps" => a.fps = val().parse().unwrap_or_else(|_| usage()),
            "--bitrate" => a.bitrate_mbps = val().parse().unwrap_or_else(|_| usage()),
            "--codec" => {
                a.codec = match val().as_str() {
                    "h264" => encode::Codec::H264,
                    "hevc" => encode::Codec::Hevc,
                    "av1" => encode::Codec::Av1,
                    _ => usage(),
                }
            }
            "--autostart" => {
                let on = match val().as_str() {
                    "on" => true,
                    "off" => false,
                    _ => usage(),
                };
                match autostart::set(on) {
                    Ok(()) => println!("автозапуск {}", if on { "включён" } else { "выключен" }),
                    Err(e) => eprintln!("не удалось изменить автозапуск: {e}"),
                }
                std::process::exit(0)
            }
            "--edit" => a.edit = Some(None),
            "--from" => a.from = Some(val().parse().unwrap_or_else(|_| usage())),
            "--to" => a.to = Some(val().parse().unwrap_or_else(|_| usage())),
            "--mute" => a.mute = true,
            "--no-notify" => a.notify = false,
            "--no-sound" => a.sound = false,
            "--no-audio" => a.audio = false,
            "--no-mic" => a.mic = false,
            "--no-mix" => a.mix = false,
            "--out" => a.output = Some(val()),
            "--size" => a.size = Some(pair(&val(), 'x')),
            "--no-trim" => a.trim = false,
            "--diag" => a.diag = true,
            "--probe" => a.probe = true,
            "--probe-amf" => a.probe_amf = true,
            "--bench-load" => a.bench_load = Some(val().parse().unwrap_or_else(|_| usage())),
            "--bench-steps" => a.bench_steps = val().parse().unwrap_or_else(|_| usage()),
            "--animate" => a.animate = Some(val().parse().unwrap_or_else(|_| usage())),
            "--click-test" => a.click_test = Some(val().parse().unwrap_or_else(|_| usage())),
            "--adapter" => a.adapter = Some(val().parse().unwrap_or_else(|_| usage())),
            // Путь к клипу сразу после --edit.
            path if matches!(a.edit, Some(None)) && !path.starts_with("--") => a.edit = Some(Some(path.to_string())),
            _ => usage(),
        }
    }
    if a.fps == 0 || a.buffer_secs == 0 || a.keyframe_secs == 0 || a.bitrate_mbps == 0 {
        usage();
    }
    a
}

/// Применяет одну настройку из файла. `false`, если имя или значение непонятны.
fn apply_setting(a: &mut Args, key: &str, value: &str) -> bool {
    fn number(value: &str, target: &mut u32) -> bool {
        match value.parse::<u32>() {
            Ok(n) if n > 0 => {
                *target = n;
                true
            }
            _ => false,
        }
    }
    fn flag(value: &str, target: &mut bool) -> bool {
        match value {
            "true" => *target = true,
            "false" => *target = false,
            _ => return false,
        }
        true
    }
    match key {
        "buffer" => number(value, &mut a.buffer_secs),
        "bitrate" => number(value, &mut a.bitrate_mbps),
        "fps" => number(value, &mut a.fps),
        "keyframe" => number(value, &mut a.keyframe_secs),
        "audio" => flag(value, &mut a.audio),
        "mic" => flag(value, &mut a.mic),
        "mix" => flag(value, &mut a.mix),
        "notify" => flag(value, &mut a.notify),
        "sound" => flag(value, &mut a.sound),
        "hotkey" => {
            a.hotkey = value.to_string();
            control::parse_hotkey(value).is_some()
        }
        "dir" => {
            a.dir = (!value.is_empty()).then(|| value.to_string());
            true
        }
        "codec" => {
            a.codec = match value {
                "h264" => encode::Codec::H264,
                "hevc" => encode::Codec::Hevc,
                "av1" => encode::Codec::Av1,
                _ => return false,
            };
            true
        }
        _ => false,
    }
}

/// Команда уже работающей программе: сообщает результат и выходит.
fn command(delivered: bool, done: &str) -> ! {
    if delivered {
        println!("{done}");
        std::process::exit(0)
    }
    eprintln!("clipper не запущен");
    std::process::exit(1)
}

fn pair(text: &str, sep: char) -> (u32, u32) {
    let mut parts = text.split(sep).map(|p| p.parse::<u32>());
    match (parts.next(), parts.next()) {
        (Some(Ok(a)), Some(Ok(b))) => (a, b),
        _ => usage(),
    }
}

fn usage() -> ! {
    eprintln!(
        "clipper                      буфер повтора: хранит последние секунды, клип по хоткею\n\
         \x20 --buffer N              сколько секунд хранить (по умолчанию 30)\n\
         \x20 --hotkey СОЧЕТАНИЕ      клавиши сохранения (по умолчанию ctrl+alt+f9)\n\
         \x20 --dir ПАПКА             куда класть клипы (по умолчанию Видео\\clipper)\n\
         \x20 --bitrate МБИТ          битрейт (по умолчанию 20), --fps N (60), --codec h264|hevc|av1\n\
         \x20 --keyframe N            ключевой кадр каждые N секунд (по умолчанию 2)\n\
         \x20 --no-mic, --no-audio    не писать микрофон; не писать звук совсем\n\
         \x20 --no-mix                микрофон отдельной второй дорожкой, а не вместе с игрой\n\
         \x20 --no-notify, --no-sound не показывать уведомление; не подавать звуковой сигнал\n\
         \x20 те же настройки лежат в файле clipper.toml рядом с программой\n\
         clipper --edit [ФАЙЛ]        окно просмотра и обрезки клипа (без файла — самый свежий)\n\
         \x20 --from С --to С         обрезать без окна: границы куска в секундах\n\
         \x20 --mute                  открыть окно без звука\n\
         clipper --autostart on|off   запускать при входе в Windows\n\
         clipper --save               сохранить клип в уже работающей программе\n\
         clipper --stop               остановить работающую программу\n\
         clipper --out файл.mp4       просто записать экран в файл: [--seconds N] [--size ШxВ]\n\
         отладка: [--diag] память и стек при сбое, [--no-trim], [--adapter N], [--probe], [--probe-amf],\n\
         \x20        [--seconds N] завершить буфер через N секунд,\n\
         \x20        [--click-test N] проиграть N тихих щелчков и напечатать их время,\n\
         \x20        [--animate N] N секунд показывать окно, меняющееся на каждом обновлении экрана,\n\
         \x20        [--bench-load N] N секунд нагружать видеокарту и считать FPS, [--bench-steps N] тяжесть"
    );
    std::process::exit(2)
}

/// Есть ли куда печатать: терминал, из которого запустили, или перенаправление.
static HAS_CONSOLE: AtomicBool = AtomicBool::new(false);

/// Программа собрана без своей консоли. Если её запустили из терминала,
/// подключаемся к нему; если вывод перенаправлен в файл, он уже работает.
fn attach_console() {
    unsafe {
        if GetStdHandle(STD_OUTPUT_HANDLE).is_ok_and(|h| !h.is_invalid() && !h.0.is_null()) {
            HAS_CONSOLE.store(true, Ordering::Relaxed);
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            return; // запуск из Проводника или автозапуск: печатать некуда
        }
        if let Ok(console) = CreateFileW(
            w!("CONOUT$"),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            Default::default(),
            None,
        ) {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, console);
            let _ = SetStdHandle(STD_ERROR_HANDLE, console);
            HAS_CONSOLE.store(true, Ordering::Relaxed);
        }
    }
}

fn main() {
    attach_console();
    let args = parse_args();
    if args.diag {
        crash::install();
    }
    if let Err(e) = run(&args) {
        eprintln!("ошибка: {e}");
        // Без терминала ошибку иначе никто не увидит.
        if !HAS_CONSOLE.load(Ordering::Relaxed) {
            unsafe {
                MessageBoxW(None, &HSTRING::from(format!("{e}")), w!("clipper: ошибка"), MB_OK | MB_ICONERROR);
            }
        }
        std::process::exit(1);
    }
}

fn run(args: &Args) -> Result<()> {
    unsafe {
        RoInitialize(RO_INIT_MULTITHREADED)?;
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    }

    if let Some(clip) = &args.edit {
        return run_edit(args, clip.clone());
    }
    if let Some(seconds) = args.animate {
        return animate::run(seconds);
    }
    if let Some(count) = args.click_test {
        return clicktest::run(count, 0.1);
    }
    stats::stage("запуск");
    let gpu = capture::Gpu::for_primary_monitor(args.adapter)?;
    println!("видеокарта: {}", gpu.adapter_name);
    stats::stage("устройство D3D11");
    if let Some(seconds) = args.bench_load {
        return bench::run(&gpu, seconds, args.bench_steps);
    }
    if args.probe_amf {
        let component = match args.codec {
            encode::Codec::H264 => "AMFVideoEncoderVCE_AVC",
            encode::Codec::Hevc => "AMFVideoEncoder_HEVC",
            encode::Codec::Av1 => "AMFVideoEncoder_AV1",
        };
        amfprobe::run(&gpu, component);
        return Ok(());
    }
    if args.probe {
        let (w, h) = args.size.unwrap_or((1920, 1080));
        return probe::run(&gpu, args.codec, w, h, args.fps);
    }

    match &args.output {
        Some(path) => run_record(args, &gpu, path)?,
        None => run_buffer(args, &gpu)?,
    }
    unsafe { MFShutdown()? };
    Ok(())
}

/// Отбирает кадры захвата: берёт самый свежий и не чаще заданной частоты.
struct FramePicker {
    interval: i64,
    last: i64,
    skipped: u64,
    /// Сколько времени картинка на экране не менялась (по 100 нс). Windows
    /// отдаёт кадр, только когда экран изменился, так что это не потери.
    idle: i64,
    /// Сколько раз между соседними кадрами прошло столько миллисекунд (для --diag).
    gaps: [u32; 64],
}

impl FramePicker {
    fn new(fps: u32) -> Self {
        Self { interval: 10_000_000 / fps as i64, last: i64::MIN, skipped: 0, idle: 0, gaps: [0; 64] }
    }

    /// Возвращает текстуру кадра и его время по общим часам (по 100 нс).
    /// Это те же часы, по которым идёт звук, поэтому дорожки совпадают.
    fn next(
        &mut self,
        cap: &capture::Capture,
    ) -> Result<
        Option<(
            windows::Graphics::Capture::Direct3D11CaptureFrame,
            windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
            i64,
        )>,
    > {
        let mut latest = None;
        while let Some(f) = cap.try_next_frame() {
            if latest.is_some() {
                self.skipped += 1;
            }
            latest = Some(f);
        }
        let Some(frame) = latest else { return Ok(None) };
        let ts = frame.SystemRelativeTime()?.Duration;
        // Запасное ограничение частоты для систем без SetMinUpdateInterval.
        if self.last != i64::MIN && ts - self.last < self.interval * 3 / 4 {
            self.skipped += 1;
            return Ok(None);
        }
        let texture = capture::frame_texture(&frame)?;
        // Кадр возвращается вместе с текстурой: пока он жив, Windows не
        // перезапишет текстуру следующим кадром.
        Ok(Some((frame, texture, ts)))
    }

    /// Кадр ушёл кодеру: следующий берём не раньше чем через интервал.
    fn accepted(&mut self, time: i64) {
        if self.last != i64::MIN {
            let gap = time - self.last;
            if gap > self.interval * 3 / 2 {
                self.idle += gap - self.interval;
            }
            let ms = ((gap + 5_000) / 10_000).clamp(0, 63) as usize;
            self.gaps[ms] += 1;
        }
        self.last = time;
    }

    /// Итог по частоте: средняя и та, что была, пока картинка менялась.
    fn rate_text(&self, submitted: u64, elapsed: f64) -> String {
        let idle = self.idle as f64 / 1e7;
        let active = (elapsed - idle).max(0.001);
        format!(
            "{:.1} кадров/с, пока картинка менялась; она стояла {:.1} с из {elapsed:.1} с, в среднем {:.1} кадров/с",
            submitted as f64 / active,
            idle,
            submitted as f64 / elapsed
        )
    }

    /// Самые частые промежутки между кадрами: «мс×сколько раз».
    fn gaps_text(&self) -> String {
        let mut gaps: Vec<(usize, u32)> = self.gaps.iter().copied().enumerate().filter(|g| g.1 > 0).collect();
        gaps.sort_by_key(|g| std::cmp::Reverse(g.1));
        gaps.iter().take(8).map(|(ms, n)| format!("{ms} мс×{n}")).collect::<Vec<_>>().join(", ")
    }
}

fn run_edit(args: &Args, clip: Option<String>) -> Result<()> {
    let Some(path) = clip.or_else(|| trim::newest_clip(&clips_dir(args))) else {
        eprintln!("в папке {} нет клипов", clips_dir(args));
        return Ok(());
    };
    if args.from.is_none() && args.to.is_none() {
        return editor::run(&path, args.mute);
    }
    // С границами в командной строке окно не нужно.
    let from = (args.from.unwrap_or(0.0) * 1e7) as i64;
    let to = args.to.map_or(i64::MAX, |s| (s * 1e7) as i64);
    let target = trim::target_path(&path);
    let (start, end) = trim::cut(&path, &target, from, to)?;
    println!(
        "обрезано: {target} (с {} по {}, {:.1} с)",
        trim::clock(start),
        trim::clock(end),
        (end - start) as f64 / 1e7
    );
    Ok(())
}

fn clips_dir(args: &Args) -> String {
    args.dir.clone().unwrap_or_else(|| {
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into());
        format!("{home}\\Videos\\clipper")
    })
}

/// Имя файла по местному времени; при совпадении добавляет номер.
fn clip_path(dir: &str) -> String {
    let t = unsafe { GetLocalTime() };
    let base = format!(
        "{dir}\\clip_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    );
    // Клип пишется в файл не сразу, поэтому выданные имена запоминаем:
    // иначе два сохранения в одну секунду получат одно имя и затрут друг друга.
    static TAKEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut taken = TAKEN.lock().unwrap();
    let mut path = format!("{base}.mp4");
    let mut n = 2;
    while std::path::Path::new(&path).exists() || taken.contains(&path) {
        path = format!("{base}_{n}.mp4");
        n += 1;
    }
    taken.push(path.clone());
    path
}

fn run_buffer(args: &Args, gpu: &capture::Gpu) -> Result<()> {
    let Some(hotkey) = control::parse_hotkey(&args.hotkey) else {
        eprintln!("не понимаю сочетание клавиш «{}»", args.hotkey);
        usage();
    };
    let hotkey_text = hotkey.text.clone();
    let (tx, rx) = mpsc::channel::<Event>();
    if !control::start(tx.clone())? {
        eprintln!("clipper уже запущен; сохранить клип: clipper --save, остановить: clipper --stop");
        return Ok(());
    }

    let dir = clips_dir(args);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("не могу создать папку {dir}: {e}");
    }

    let tray = tray::start(
        tx.clone(),
        hotkey,
        tray::Info {
            tooltip: format!("clipper — последние {} с, клип: {hotkey_text}", args.buffer_secs),
            hotkey_text: hotkey_text.clone(),
            clips_dir: dir.clone(),
            settings_path: config::path().display().to_string(),
        },
    );
    let (hotkey_registered, icon_shown) =
        tray.as_ref().map_or((false, false), |(t, _)| (t.hotkey_registered, t.icon_shown));
    println!("иконка в трее: {}", if icon_shown { "показана" } else { "не удалось показать" });

    // Обработчик WGC вызывается в чужом потоке и только будит основной цикл.
    let cap = capture::Capture::start(gpu, args.fps, move || {
        let _ = tx.send(Event::Frame);
    })?;
    // H.264 и HEVC требуют чётных размеров.
    let (width, height) = (cap.width & !1, cap.height & !1);
    println!("захват: {width}x{height}, до {} кадров/с", args.fps);
    stats::stage("захват");

    let bitrate = args.bitrate_mbps * 1_000_000;
    let mut enc =
        hwenc::HwEncoder::new(gpu, width, height, args.fps, bitrate, args.codec, args.keyframe_secs)?;
    println!("кодер: {} (аппаратный)", enc.name);
    stats::stage("кодер");

    // Место под окно плюс одну группу кадров, с запасом на всплески битрейта.
    let capacity = (bitrate as usize / 8) * (args.buffer_secs + args.keyframe_secs) as usize * 5 / 4
        + (1 << 20);
    let mut ring = ring::Ring::new(capacity, args.buffer_secs);
    println!(
        "буфер: последние {} с, до {:.0} МБ в памяти",
        args.buffer_secs,
        capacity as f64 / 1_048_576.0
    );
    if hotkey_registered {
        println!("сохранить клип: {hotkey_text}, меню иконки или «clipper --save»; выход: меню или «clipper --stop»");
    } else {
        println!(
            "внимание: сочетание {hotkey_text} занято другой программой; \
             сохранить клип можно из меню иконки, другое сочетание — в настройках"
        );
        if let Some((t, _)) = &tray {
            t.notify(
                "clipper: сочетание клавиш занято",
                &format!("{hotkey_text} уже использует другая программа. Клип можно сохранить из меню иконки."),
                None,
            );
        }
    }

    // Звук хранится чуть дольше видео: клип начинается с ключевого кадра,
    // а он может стоять раньше начала окна.
    let stop_audio = Arc::new(AtomicBool::new(false));
    let mut tracks: Vec<audio::Track> = Vec::new();
    if args.audio {
        let window = args.buffer_secs + args.keyframe_secs + 2;
        use audio::Source::{Microphone, System};
        if args.mic && args.mix {
            tracks = audio::start_mixed(&[System, Microphone], window, stop_audio.clone());
        } else {
            tracks.push(audio::Track::start(System, window, stop_audio.clone()));
            if args.mic {
                tracks.push(audio::Track::start(Microphone, window, stop_audio.clone()));
            }
        }
        let names: Vec<&str> = tracks.iter().map(|t| t.source.label()).collect();
        let layout = match (args.mic, args.mix) {
            (true, true) => "сведены в одну дорожку",
            (true, false) => "отдельными дорожками",
            (false, _) => "одна дорожка",
        };
        println!("звук: {} ({layout}, AAC 160 кбит/с)", names.join(", "));
    }

    let started_at = Instant::now();
    let deadline = args.seconds.map(|s| started_at + Duration::from_secs(s));
    // Наименьшее отставание кадра от общих часов: проверка, что видео и звук
    // действительно идут по одним часам.
    let mut frame_delay = i64::MAX;
    // При запуске драйвер и кодер трогают десятки мегабайт, которые потом
    // не нужны. Через несколько секунд работы выгружаем всё разом: обратно
    // в память вернутся только страницы, которые запись реально использует.
    let mut trim_at = args.trim.then(|| started_at + Duration::from_secs(3));
    let mut report_at = started_at + Duration::from_secs(10);
    // Раз в секунду отдаём системе память под свободной частью буфера.
    let mut release_at = started_at + Duration::from_secs(1);

    let mut picker = FramePicker::new(args.fps);
    let (mut submitted, mut dropped, mut clips) = (0u64, 0u64, 0u32);
    let mut last_save: Option<Instant> = None;
    let mut savers: Vec<std::thread::JoinHandle<()>> = Vec::new();

    loop {
        let now = Instant::now();
        if deadline.is_some_and(|d| now >= d) {
            break;
        }
        if trim_at.is_some_and(|t| now >= t) {
            trim_at = None;
            stats::stage("прогрев (3 с работы)");
            stats::trim();
        }
        if now >= release_at {
            release_at = now + Duration::from_secs(1);
            ring.release_free();
        }
        if args.diag && now >= report_at {
            report_at = now + Duration::from_secs(10);
            let (working, _) = stats::memory_mb();
            println!(
                "  {:>4.0} с: в буфере {:.1} с, {:.1} МБ, {} пакетов; память процесса {:.1} МБ",
                started_at.elapsed().as_secs_f64(),
                ring.span_secs(),
                ring.used() as f64 / 1_048_576.0,
                ring.len(),
                working
            );
        }

        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Frame) => {
                enc.poll(&mut ring)?;
                if let Some((frame, texture, time)) = picker.next(&cap)? {
                    frame_delay = frame_delay.min(audio::now() - time);
                    if enc.submit(gpu, &texture, time, picker.interval, Some(Box::new(frame)))? {
                        picker.accepted(time);
                        submitted += 1;
                    } else {
                        dropped += 1; // кодер ещё занят предыдущим кадром
                    }
                }
                enc.poll(&mut ring)?;
            }
            Ok(Event::Save) => {
                // Повторные нажатия подряд дали бы почти одинаковые клипы.
                if last_save.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                    continue;
                }
                last_save = Some(Instant::now());
                enc.poll(&mut ring)?;
                let end = audio::now();
                match ring.snapshot_at(end, args.buffer_secs) {
                    Some(clip) => {
                        clips += 1;
                        if args.sound {
                            tray::play_saved_sound();
                        }
                        let path = clip_path(&dir);
                        // Клип начинается с ключевого кадра, поэтому может быть
                        // длиннее окна, но не больше чем на одну группу кадров.
                        // Если ключевой кадр ещё старше (экран давно не менялся),
                        // клип берётся ровно по окну.
                        let window = args.buffer_secs as i64 * 10_000_000;
                        let group = args.keyframe_secs as i64 * 10_000_000;
                        let first = clip.packets[0].time;
                        let start = if first >= end - window - group { first } else { end - window };
                        // Программа работает дольше окна, а видео в буфере меньше:
                        // кодер превысил битрейт, и старые кадры вытеснены раньше срока.
                        let overflow = started_at.elapsed() > Duration::from_secs((args.buffer_secs + args.keyframe_secs + 1) as u64)
                            && first > end - window + 10_000_000;
                        if overflow {
                            println!(
                                "внимание: в буфер поместилось только {:.1} с из {}: картинка слишком сложная для битрейта {} Мбит/с",
                                (end - first) as f64 / 1e7,
                                args.buffer_secs,
                                args.bitrate_mbps
                            );
                        }
                        let format = clip::ClipFormat {
                            codec: args.codec,
                            width,
                            height,
                            fps: args.fps,
                            bitrate,
                            sequence_header: enc.sequence_header.clone(),
                        };
                        let diag = args.diag;
                        let notifier = tray.as_ref().map(|(t, _)| *t).filter(|_| args.notify);
                        let sources = audio::clip_tracks(&tracks);
                        // Запись идёт в отдельном потоке, чтобы не терять кадры.
                        savers.push(std::thread::spawn(move || {
                            // Звук доходит до буфера с небольшой задержкой:
                            // ждём, чтобы конец клипа не остался без него.
                            if !sources.is_empty() {
                                std::thread::sleep(Duration::from_millis(400));
                            }
                            let begun = Instant::now();
                            let audio: Vec<clip::AudioClip> = sources
                                .iter()
                                .map(|(ring, media_type)| clip::AudioClip {
                                    media_type: media_type.lock().unwrap().clone(),
                                    clip: ring.lock().unwrap().snapshot_range(start, end),
                                })
                                .filter(|a| !a.media_type.is_empty() && !a.clip.packets.is_empty())
                                .collect();
                            if diag {
                                println!("CLIPSTART {start}");
                            }
                            match clip::write(&path, &format, &clip, &audio, start, end) {
                                Ok(secs) => {
                                    let megabytes = (clip.data.len()
                                        + audio.iter().map(|a| a.clip.data.len()).sum::<usize>())
                                        as f64
                                        / 1_048_576.0;
                                    println!(
                                        "клип сохранён: {path} ({secs:.1} с, {megabytes:.1} МБ, звуковых дорожек: {}, записан за {:.2} с)",
                                        audio.len(),
                                        begun.elapsed().as_secs_f64()
                                    );
                                    if let Some(t) = notifier {
                                        let name = path.rsplit('\\').next().unwrap_or(&path);
                                        t.notify(
                                            "Клип сохранён",
                                            &format!(
                                                "{name} — {secs:.0} с, {megabytes:.0} МБ. {}",
                                                if overflow {
                                                    "Клип короче заданного: буфер переполнен, снизьте bitrate или buffer."
                                                } else {
                                                    "Щёлкните, чтобы обрезать."
                                                }
                                            ),
                                            Some(&path),
                                        );
                                    }
                                }
                                Err(e) => {
                                    eprintln!("не удалось сохранить клип {path}: {e}");
                                    if let Some(t) = notifier {
                                        t.notify("Клип не сохранён", &format!("{e}"), None);
                                    }
                                }
                            }
                        }));
                    }
                    None => println!("в буфере пока нет ни одного ключевого кадра, клип не сохранён"),
                }
            }
            Ok(Event::Quit) => break,
            // Картинка на экране не менялась: забираем то, что кодер доделал.
            Err(mpsc::RecvTimeoutError::Timeout) => enc.poll(&mut ring)?,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let elapsed = started_at.elapsed().as_secs_f64();
    for saver in savers {
        let _ = saver.join();
    }
    // Иконку надо убрать самим, иначе она останется висеть до наведения мыши.
    if let Some((t, thread)) = tray {
        t.close();
        let _ = thread.join();
    }
    if frame_delay != i64::MAX {
        println!(
            "видео: наименьшее отставание кадра от общих часов {:.1} мс",
            frame_delay as f64 / 10_000.0
        );
    }
    stop_audio.store(true, Ordering::Relaxed);
    for track in &mut tracks {
        track.join();
        let s = &track.stats;
        let secs = |samples: u64| samples as f64 / audio::RATE as f64;
        println!(
            "{}: пакетов {}, добавлено тишины {:.1} с, выброшено {:.2} с, открытий устройства {}, задержка первого пакета {:.1} мс",
            track.source.label(),
            s.packets.load(Ordering::Relaxed),
            secs(s.silence_samples.load(Ordering::Relaxed)),
            secs(s.dropped_samples.load(Ordering::Relaxed)),
            s.opened.load(Ordering::Relaxed),
            s.first_delay.load(Ordering::Relaxed) as f64 / 10_000.0
        );
    }
    stats::stage("конец работы");
    if args.diag {
        stats::dump("конец работы, всё ещё запущено");
    }
    println!(
        "кадров отдано кодеру: {submitted} ({}), пропущено лишних: {}, потеряно: {dropped}",
        picker.rate_text(submitted, elapsed),
        picker.skipped
    );
    if args.diag {
        println!("промежутки между кадрами: {}", picker.gaps_text());
    }
    println!(
        "пакетов получено: {} (ключевых {}), средний битрейт {:.1} Мбит/с; клипов сохранено: {clips}",
        enc.packets,
        enc.keyframes,
        enc.bytes as f64 * 8.0 / 1_000_000.0 / elapsed
    );
    println!(
        "буфер в конце: {:.1} с, {:.1} из {:.0} МБ; вытеснено раньше срока: {}, не влезло: {}",
        ring.span_secs(),
        ring.used() as f64 / 1_048_576.0,
        ring.capacity() as f64 / 1_048_576.0,
        ring.evicted_early,
        enc.oversized
    );
    stats::print(elapsed);
    drop(cap);
    Ok(())
}

fn run_record(args: &Args, gpu: &capture::Gpu, output: &str) -> Result<()> {
    let seconds = args.seconds.unwrap_or(10);
    let (tx, rx) = mpsc::channel::<()>();
    let cap = capture::Capture::start(gpu, args.fps, move || {
        let _ = tx.send(());
    })?;
    let (width, height) = (cap.width & !1, cap.height & !1);
    println!("захват: {width}x{height}, до {} кадров/с", args.fps);
    stats::stage("захват");

    let mut enc = encode::Encoder::new(
        gpu,
        output,
        width,
        height,
        args.size.unwrap_or((width, height)),
        args.fps,
        args.bitrate_mbps * 1_000_000,
        args.codec,
    )?;
    for line in enc.describe_transforms() {
        println!("{line}");
    }
    stats::stage("кодер");

    let started = Instant::now();
    let deadline = started + Duration::from_secs(seconds);
    let mut trim_at = args.trim.then(|| started + Duration::from_secs(3));
    let mut picker = FramePicker::new(args.fps);
    let (mut written, mut dropped) = (0u64, 0u64);
    let mut first: Option<i64> = None;

    while Instant::now() < deadline {
        if trim_at.is_some_and(|t| Instant::now() >= t) {
            trim_at = None;
            stats::stage("прогрев (3 с записи)");
            stats::trim();
        }
        if rx.recv_timeout(Duration::from_millis(100)).is_err() {
            continue; // картинка на экране не менялась
        }
        let Some((_frame, texture, time)) = picker.next(&cap)? else { continue };
        let since_start = time - *first.get_or_insert(time);
        if enc.write_frame(gpu, &texture, since_start, picker.interval)? {
            picker.accepted(time);
            written += 1;
        } else {
            dropped += 1; // кодер не успевает, свободных текстур нет
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    stats::stage("конец записи");
    if args.diag {
        stats::dump("конец записи, всё ещё работает");
    }
    drop(cap);
    enc.finish()?;

    let size = std::fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    println!(
        "записано кадров: {written} за {elapsed:.1} с ({:.1} кадров/с), пропущено лишних: {}, потеряно: {dropped}",
        written as f64 / elapsed,
        picker.skipped
    );
    println!(
        "файл: {output} ({:.1} МБ, {:.1} Мбит/с)",
        size as f64 / 1_048_576.0,
        size as f64 * 8.0 / 1_000_000.0 / elapsed
    );
    stats::print(elapsed);
    Ok(())
}
