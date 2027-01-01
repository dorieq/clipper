//! Окно просмотра и обрезки клипа (`clipper --edit файл`).
//!
//! Работает отдельным процессом, чтобы проигрыватель и декодер не занимали
//! память в программе, которая пишет буфер. Сверху видео, снизу шкала с
//! метками начала и конца; кусок сохраняется без перекодирования (`trim`).

use std::cell::RefCell;

use windows::core::{w, Result, GUID, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::{
    IMFPMediaPlayer, IMFPMediaPlayerCallback, MFPCreateMediaPlayer, MFP_MEDIAPLAYER_STATE_STOPPED, MFP_OPTION_NONE,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_CONTROL, VK_ESCAPE, VK_LEFT, VK_MENU, VK_RETURN,
    VK_RIGHT, VK_SPACE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::trim::{self, clock, Scan};

const SECOND: i64 = 10_000_000;
/// Короче этого кусок сделать нельзя.
const MIN_LENGTH: i64 = SECOND / 5;

const CMD_PLAY: usize = 1;
const CMD_START: usize = 2;
const CMD_END: usize = 3;
const CMD_SAVE: usize = 4;
const CMD_REVEAL: usize = 5;
const BUTTONS: [(usize, &str, i32); 5] = [
    (CMD_PLAY, "Пауза (пробел)", 130),
    (CMD_START, "Начало здесь (I)", 140),
    (CMD_END, "Конец здесь (O)", 140),
    (CMD_SAVE, "Сохранить кусок (Enter)", 190),
    (CMD_REVEAL, "Показать в папке", 140),
];

const BACKGROUND: COLORREF = COLORREF(0x00201e1e);
const TRACK: COLORREF = COLORREF(0x00403c3c);
const SELECTED: COLORREF = COLORREF(0x00c8823c);
const KEYFRAME: COLORREF = COLORREF(0x00787272);
const HANDLE: COLORREF = COLORREF(0x00ffffff);
const PLAYHEAD: COLORREF = COLORREF(0x004040e8);
const TEXT: COLORREF = COLORREF(0x00d8d4d4);

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    None,
    Start,
    End,
    Playhead,
}

struct State {
    window: HWND,
    video: HWND,
    buttons: Vec<HWND>,
    player: IMFPMediaPlayer,
    path: String,
    scan: Scan,
    start: i64,
    end: i64,
    position: i64,
    playing: bool,
    drag: Drag,
    status: String,
    saved: Option<String>,
    scale: f32,
    font: HFONT,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Выполняет действие над состоянием окна. Если состояние занято (сообщение
/// пришло изнутри другого обработчика) или окна уже нет, ничего не делает.
fn with_state<R>(action: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(action)))
}

struct Layout {
    video: RECT,
    panel: RECT,
    timeline: RECT,
    status: RECT,
    buttons: Vec<RECT>,
}

fn layout(client: RECT, scale: f32) -> Layout {
    let px = |v: i32| (v as f32 * scale) as i32;
    let (width, height) = (client.right, client.bottom);
    let top = (height - px(118)).max(0);
    let mut x = px(20);
    let buttons = BUTTONS
        .iter()
        .map(|&(_, _, w)| {
            let rect = RECT { left: x, top: height - px(42), right: x + px(w), bottom: height - px(12) };
            x += px(w + 8);
            rect
        })
        .collect();
    Layout {
        video: RECT { left: 0, top: 0, right: width, bottom: top },
        panel: RECT { left: 0, top, right: width, bottom: height },
        timeline: RECT { left: px(20), top: top + px(14), right: (width - px(20)).max(px(21)), bottom: top + px(42) },
        status: RECT { left: px(20), top: top + px(48), right: width - px(20), bottom: top + px(70) },
        buttons,
    }
}

impl State {
    unsafe fn layout(&self) -> Layout {
        let mut client = RECT::default();
        let _ = GetClientRect(self.window, &mut client);
        layout(client, self.scale)
    }

    fn time_to_x(&self, timeline: &RECT, time: i64) -> i32 {
        let width = (timeline.right - timeline.left) as i64;
        timeline.left + (time.clamp(0, self.scan.duration) * width / self.scan.duration.max(1)) as i32
    }

    fn x_to_time(&self, timeline: &RECT, x: i32) -> i64 {
        let width = (timeline.right - timeline.left).max(1) as i64;
        ((x - timeline.left) as i64 * self.scan.duration / width).clamp(0, self.scan.duration)
    }

    unsafe fn redraw(&self) {
        let panel = self.layout().panel;
        let _ = InvalidateRect(Some(self.window), Some(&panel), false);
    }

    unsafe fn set_playing(&mut self, playing: bool) {
        if self.playing != playing {
            self.playing = playing;
            let label = if playing { "Пауза (пробел)" } else { "Играть (пробел)" };
            let _ = SetWindowTextW(self.buttons[0], &HSTRING::from(label));
        }
    }

    unsafe fn seek(&mut self, time: i64) {
        let time = time.clamp(0, (self.scan.duration - SECOND / 100).max(0));
        // После конца файла проигрыватель остановлен и кадр не показывает.
        if self.player.GetState().is_ok_and(|s| s == MFP_MEDIAPLAYER_STATE_STOPPED) {
            let _ = self.player.Pause();
        }
        let _ = self.player.SetPosition(&GUID::zeroed(), &trim::position(time));
        self.position = time;
        self.redraw();
    }

    unsafe fn toggle_play(&mut self) {
        if self.playing {
            let _ = self.player.Pause();
            self.set_playing(false);
        } else {
            // Играем только выбранный кусок.
            if self.position < self.start || self.position >= self.end - SECOND / 10 {
                self.seek(self.start);
            }
            let _ = self.player.Play();
            self.set_playing(true);
        }
    }

    unsafe fn set_start(&mut self, time: i64) {
        let limit = self.scan.keyframe_at((self.end - MIN_LENGTH).max(0));
        self.start = self.scan.keyframe_at(time).min(limit);
        self.selection_changed();
    }

    unsafe fn set_end(&mut self, time: i64) {
        self.end = time.clamp(self.start + MIN_LENGTH, self.scan.duration.max(self.start + MIN_LENGTH));
        self.selection_changed();
    }

    unsafe fn selection_changed(&mut self) {
        self.status = format!(
            "Кусок: {} – {}  ({:.1} с из {:.1} с). Начало встаёт на ключевой кадр — они отмечены штрихами.",
            clock(self.start),
            clock(self.end),
            (self.end - self.start) as f64 / 1e7,
            self.scan.duration as f64 / 1e7
        );
        self.redraw();
    }

    unsafe fn save(&mut self) {
        let _ = self.player.Pause();
        self.set_playing(false);
        let target = trim::target_path(&self.path);
        self.status = match trim::cut(&self.path, &target, self.start, self.end) {
            Ok((start, end)) => {
                let name = target.rsplit('\\').next().unwrap_or(&target).to_string();
                self.saved = Some(target);
                format!("Сохранено: {name}  ({:.1} с). Исходный клип не изменён.", (end - start) as f64 / 1e7)
            }
            Err(e) => {
                let _ = std::fs::remove_file(&target);
                format!("Не удалось сохранить: {e}")
            }
        };
        self.redraw();
    }

    unsafe fn reveal(&self) {
        let file = self.saved.as_ref().unwrap_or(&self.path);
        ShellExecuteW(
            None,
            w!("open"),
            w!("explorer.exe"),
            &HSTRING::from(format!("/select,\"{file}\"")),
            None,
            SW_SHOWNORMAL,
        );
    }

    unsafe fn command(&mut self, command: usize) {
        match command {
            CMD_PLAY => self.toggle_play(),
            CMD_START => self.set_start(self.position),
            CMD_END => self.set_end(self.position),
            CMD_SAVE => self.save(),
            CMD_REVEAL => self.reveal(),
            _ => {}
        }
    }

    /// Раз в кадр: положение проигрывателя и остановка в конце куска.
    unsafe fn tick(&mut self) {
        if !self.playing || self.drag != Drag::None {
            return;
        }
        if let Ok(value) = self.player.GetPosition(&GUID::zeroed()) {
            self.position = trim::position_value(&value);
        }
        let stopped = self.player.GetState().is_ok_and(|s| s == MFP_MEDIAPLAYER_STATE_STOPPED);
        if self.position >= self.end || (stopped && self.position > 0) {
            let _ = self.player.Pause();
            self.set_playing(false);
            self.position = self.position.min(self.end);
        }
        self.redraw();
    }

    unsafe fn mouse_down(&mut self, x: i32, y: i32) {
        let timeline = self.layout().timeline;
        let reach = (8.0 * self.scale) as i32;
        if y < timeline.top - reach || y > timeline.bottom + reach {
            return;
        }
        let (start_x, end_x) = (self.time_to_x(&timeline, self.start), self.time_to_x(&timeline, self.end));
        self.drag = if (x - end_x).abs() <= reach && (x - end_x).abs() <= (x - start_x).abs() {
            Drag::End
        } else if (x - start_x).abs() <= reach {
            Drag::Start
        } else {
            Drag::Playhead
        };
        if self.playing {
            let _ = self.player.Pause();
            self.set_playing(false);
        }
        SetCapture(self.window);
        self.mouse_move(x);
    }

    unsafe fn mouse_move(&mut self, x: i32) {
        let timeline = self.layout().timeline;
        let time = self.x_to_time(&timeline, x);
        match self.drag {
            Drag::None => {}
            Drag::Playhead => self.seek(time),
            Drag::Start => {
                self.set_start(time);
                self.seek(self.start);
            }
            Drag::End => {
                self.set_end(time);
                self.seek(self.end);
            }
        }
    }

    unsafe fn paint(&self, target: HDC) {
        let l = self.layout();
        let (width, height) = (l.panel.right - l.panel.left, l.panel.bottom - l.panel.top);
        // Рисуем в памяти и переносим одним куском, чтобы шкала не мерцала.
        let dc = CreateCompatibleDC(Some(target));
        let bitmap = CreateCompatibleBitmap(target, width.max(1), height.max(1));
        let old_bitmap = SelectObject(dc, bitmap.into());
        let _ = SetViewportOrgEx(dc, 0, -l.panel.top, None);

        let fill = |rect: RECT, color: COLORREF| {
            let brush = CreateSolidBrush(color);
            FillRect(dc, &rect, brush);
            let _ = DeleteObject(brush.into());
        };
        let bar = |x: i32, half: i32, top: i32, bottom: i32, color: COLORREF| {
            fill(RECT { left: x - half, top, right: x + half.max(1), bottom }, color);
        };
        let px = |v: i32| (v as f32 * self.scale) as i32;
        let t = l.timeline;

        fill(l.panel, BACKGROUND);
        fill(t, TRACK);
        let (start_x, end_x) = (self.time_to_x(&t, self.start), self.time_to_x(&t, self.end));
        fill(RECT { left: start_x, top: t.top, right: end_x, bottom: t.bottom }, SELECTED);
        for &key in &self.scan.keyframes {
            bar(self.time_to_x(&t, key), 0, t.bottom - px(7), t.bottom, KEYFRAME);
        }
        bar(start_x, px(2), t.top - px(4), t.bottom + px(4), HANDLE);
        bar(end_x, px(2), t.top - px(4), t.bottom + px(4), HANDLE);
        bar(self.time_to_x(&t, self.position), px(1), t.top - px(8), t.bottom + px(8), PLAYHEAD);

        let old_font = SelectObject(dc, self.font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, TEXT);
        let mut text: Vec<u16> = format!("{}   {}", clock(self.position), self.status).encode_utf16().collect();
        let mut rect = l.status;
        DrawTextW(dc, &mut text, &mut rect, DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX);
        SelectObject(dc, old_font);

        let _ = SetViewportOrgEx(dc, 0, 0, None);
        let _ = BitBlt(target, l.panel.left, l.panel.top, width, height, Some(dc), 0, 0, SRCCOPY);
        SelectObject(dc, old_bitmap);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(dc);
    }

    unsafe fn arrange(&self) {
        let l = self.layout();
        let place = |window: HWND, r: &RECT| {
            let _ = MoveWindow(window, r.left, r.top, r.right - r.left, r.bottom - r.top, true);
        };
        place(self.video, &l.video);
        for (button, rect) in self.buttons.iter().zip(&l.buttons) {
            place(*button, rect);
        }
        let _ = self.player.UpdateVideo();
    }
}

fn point(lparam: LPARAM) -> (i32, i32) {
    ((lparam.0 & 0xffff) as i16 as i32, ((lparam.0 >> 16) & 0xffff) as i16 as i32)
}

unsafe extern "system" fn window_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_TIMER => {
            with_state(|s| s.tick());
        }
        WM_SIZE => {
            with_state(|s| s.arrange());
        }
        WM_COMMAND => {
            with_state(|s| s.command(wparam.0 & 0xffff));
            // Иначе пробел достанется кнопке, на которую нажимали последней.
            let _ = SetFocus(Some(window));
        }
        WM_LBUTTONDOWN => {
            let (x, y) = point(lparam);
            with_state(|s| s.mouse_down(x, y));
        }
        WM_MOUSEMOVE => {
            with_state(|s| s.mouse_move(point(lparam).0));
        }
        WM_LBUTTONUP => {
            with_state(|s| s.drag = Drag::None);
            let _ = ReleaseCapture();
        }
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(window, &mut paint);
            with_state(|s| s.paint(dc));
            let _ = EndPaint(window, &paint);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_GETMINMAXINFO => {
            let info = lparam.0 as *mut MINMAXINFO;
            (*info).ptMinTrackSize.x = 860;
            (*info).ptMinTrackSize.y = 420;
        }
        WM_DESTROY => {
            let state = STATE.with(|s| s.try_borrow_mut().ok().and_then(|mut s| s.take()));
            if let Some(state) = state {
                let _ = state.player.Shutdown();
                let _ = DeleteObject(state.font.into());
            }
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(window, message, wparam, lparam),
    }
    LRESULT(0)
}

/// Окно, в которое рисует проигрыватель.
unsafe extern "system" fn video_proc(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            BeginPaint(window, &mut paint);
            with_state(|s| {
                let _ = s.player.UpdateVideo();
            });
            let _ = EndPaint(window, &paint);
            LRESULT(0)
        }
        // Щелчок по видео — то же, что пробел.
        WM_LBUTTONDOWN => {
            with_state(|s| s.toggle_play());
            LRESULT(0)
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
}

/// Клавиши обрабатываются до кнопок, чтобы работать при любом фокусе.
unsafe fn key(code: u32) -> bool {
    let held = |key: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| GetKeyState(key.0 as i32) < 0;
    if held(VK_CONTROL) || held(VK_MENU) {
        return false;
    }
    let handled = with_state(|s| {
        match code {
            c if c == VK_SPACE.0 as u32 => s.toggle_play(),
            c if c == VK_RETURN.0 as u32 => s.save(),
            c if c == VK_LEFT.0 as u32 || c == VK_RIGHT.0 as u32 => {
                let _ = s.player.Pause();
                s.set_playing(false);
                s.seek(s.position + if c == VK_LEFT.0 as u32 { -SECOND } else { SECOND });
            }
            0x49 => s.set_start(s.position), // I
            0x4F => s.set_end(s.position),   // O
            _ => return false,
        }
        true
    });
    handled == Some(true)
}

pub fn run(path: &str, muted: bool) -> Result<()> {
    unsafe {
        let scan = trim::scan(path)?;
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let module = GetModuleHandleW(None)?;
        let cursor = LoadCursorW(None, IDC_ARROW)?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: module.into(),
            hCursor: cursor,
            lpszClassName: w!("clipper-editor"),
            ..Default::default()
        });
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(video_proc),
            hInstance: module.into(),
            hCursor: cursor,
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            lpszClassName: w!("clipper-video"),
            ..Default::default()
        });

        let name = path.rsplit('\\').next().unwrap_or(path);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("clipper-editor"),
            &HSTRING::from(format!("clipper — {name}")),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1280,
            838,
            None,
            None,
            Some(module.into()),
            None,
        )?;
        let scale = GetDpiForWindow(window).max(96) as f32 / 96.0;
        let font = CreateFontW(
            -(14.0 * scale) as i32,
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        );
        let child = |class: PCWSTR, text: &str, style: WINDOW_STYLE, id: usize| {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                &HSTRING::from(text),
                WS_CHILD | WS_VISIBLE | style,
                0,
                0,
                10,
                10,
                Some(window),
                Some(HMENU(id as *mut _)),
                Some(module.into()),
                None,
            )
        };
        let video = child(w!("clipper-video"), "", WINDOW_STYLE(0), 0)?;
        let mut buttons = Vec::new();
        for (id, label, _) in BUTTONS {
            let button = child(w!("BUTTON"), label, WINDOW_STYLE(0), id)?;
            SendMessageW(button, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            buttons.push(button);
        }

        let mut player = None;
        MFPCreateMediaPlayer(
            &HSTRING::from(path),
            true,
            MFP_OPTION_NONE,
            None::<&IMFPMediaPlayerCallback>,
            Some(video),
            Some(&mut player),
        )?;
        let player = player.unwrap();
        if muted {
            let _ = player.SetMute(true);
        }

        let mut state = State {
            window,
            video,
            buttons,
            player,
            path: path.to_string(),
            start: scan.keyframes.first().copied().unwrap_or(0),
            end: scan.duration,
            scan,
            position: 0,
            playing: true,
            drag: Drag::None,
            status: String::new(),
            saved: None,
            scale,
            font,
        };
        state.selection_changed();
        STATE.with(|s| *s.borrow_mut() = Some(state));

        // Окно в размер под масштаб экрана, затем показать.
        let _ = SetWindowPos(
            window,
            None,
            0,
            0,
            (1280.0 * scale) as i32,
            (838.0 * scale) as i32,
            SWP_NOMOVE | SWP_NOZORDER,
        );
        let _ = ShowWindow(window, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(window);
        SetTimer(Some(window), 1, 33, None);

        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            if message.message == WM_KEYDOWN {
                if message.wParam.0 as u32 == VK_ESCAPE.0 as u32 {
                    let _ = DestroyWindow(window);
                    continue;
                }
                if key(message.wParam.0 as u32) {
                    continue;
                }
            }
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        Ok(())
    }
}
