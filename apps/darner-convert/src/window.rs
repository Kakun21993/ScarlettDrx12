//! The converter's window: plain Win32 controls on one fixed-size window, laid out in
//! 96-DPI units and scaled for the monitor it is on (per-monitor DPI, re-laid out on
//! `WM_DPICHANGED`), in the system's message font.
//!
//! Scans and the conversion run on worker threads. A worker never touches the window: it
//! sends its reports down a channel and posts `WAKE` (once until the window has drained
//! the channel, so a fast conversion does not flood the message queue); the window feeds
//! them to `state::next` and repaints from the result. Reports carry the generation of the
//! folders they were made for, so a scan of folders since changed is dropped.
//!
//! Closing the window while converting asks the worker to cancel and closes only once it
//! has reported back.
//!
//! The window's state lives in a thread-local on the UI thread. Handlers that open a modal
//! loop (the folder picker) release it first, and a message that arrives while it is held
//! (an edit field's `EN_CHANGE` from our own `SetWindowTextW`) goes to `DefWindowProcW`.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Arc;
use std::thread::JoinHandle;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    COLOR_BTNFACE, CreateFontIndirectW, DeleteObject, GetSysColorBrush, HBRUSH, HDC, HFONT, HGDIOBJ, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::{SS_ENDELLIPSIS, SS_LEFT, SS_NOPREFIX};
use windows::Win32::UI::Controls::{
    ICC_PROGRESS_CLASS, ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, PBM_SETPOS, PBM_SETRANGE32,
    PBS_SMOOTH, PROGRESS_CLASSW,
};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
    SetProcessDpiAwarenessContext, SystemParametersInfoForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
    SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_PUSHBUTTON, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, ES_AUTOHSCROLL, EN_CHANGE, GetMessageW, GetWindowTextLengthW, GetWindowTextW, HMENU, IDC_ARROW,
    IsDialogMessageW, KillTimer, LoadCursorW, MB_ICONERROR, MB_OK, MSG, MessageBoxW, NONCLIENTMETRICSW,
    PostMessageW, PostQuitMessage, RegisterClassExW, SPI_GETNONCLIENTMETRICS, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOZORDER, SW_SHOW, SendMessageW, SetTimer, SetWindowPos, SetWindowTextW, ShowWindow, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_CTLCOLORSTATIC, WM_DESTROY, WM_DPICHANGED,
    WM_SETFONT, WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE, WS_EX_CONTROLPARENT, WS_MINIMIZEBOX,
    WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

use crate::backend::{Backend, Progress, Scan};
use crate::state::{self, BAR, Event, Found, Phase, State};

/// How `run` is started.
pub struct Run {
    /// Press Convert by itself a second after the first scan (`--demo`).
    pub auto_start: bool,
    /// Close the window after this many milliseconds.
    pub exit_after_ms: Option<u32>,
}

/// A worker's report has been sent; the window drains the channel.
const WAKE: u32 = WM_APP + 1;

const TIMER_RESCAN: usize = 1;
const TIMER_EXIT: usize = 2;
const TIMER_AUTOSTART: usize = 3;
/// Typing in a folder field rescans after this pause.
const RESCAN_MS: u32 = 600;

/// Client area in 96-DPI units.
const CLIENT_W: i32 = 680;
const CLIENT_H: i32 = 308;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Label,
    /// A label in the warning colour.
    Warning,
    Edit,
    Button,
    Bar,
}

/// The controls, by index into `LAYOUT`.
#[derive(Clone, Copy)]
#[repr(usize)]
enum C {
    InputEdit = 1,
    InputBrowse = 2,
    OutputEdit = 4,
    OutputBrowse = 5,
    Convert = 6,
    Found = 7,
    Converted = 8,
    Space = 9,
    Warning = 10,
    Overall = 12,
    Current = 13,
    File = 15,
    Status = 16,
}

/// Each control: kind, initial text, and x, y, width, height in 96-DPI units. Its id is
/// 100 plus its index.
const LAYOUT: [(Kind, &str, [i32; 4]); 18] = [
    (Kind::Label, "Input folder (game):", [12, 16, 130, 20]),
    (Kind::Edit, "", [146, 12, 420, 24]),
    (Kind::Button, "Browse...", [574, 12, 94, 24]),
    (Kind::Label, "Output folder:", [12, 48, 130, 20]),
    (Kind::Edit, "", [146, 44, 420, 24]),
    (Kind::Button, "Browse...", [574, 44, 94, 24]),
    (Kind::Button, "Convert", [12, 84, 120, 50]),
    (Kind::Label, "", [146, 84, 522, 18]),
    (Kind::Label, "", [146, 102, 522, 18]),
    (Kind::Label, "", [146, 120, 522, 18]),
    (Kind::Warning, "", [12, 144, 656, 34]),
    (Kind::Label, "Overall", [12, 186, 60, 18]),
    (Kind::Bar, "", [76, 186, 592, 18]),
    (Kind::Label, "", [12, 212, 656, 18]),
    (Kind::Label, "This file", [12, 234, 60, 16]),
    (Kind::Bar, "", [76, 234, 592, 14]),
    (Kind::Label, "", [12, 258, 656, 18]),
    (
        Kind::Label,
        "The original files are never changed or deleted: only the output folder is written.",
        [12, 282, 656, 18],
    ),
];

/// A report from a worker.
struct Report {
    generation: u64,
    event: Event,
    /// A finished scan's list, kept for the conversion.
    scan: Option<Arc<Scan>>,
}

/// A worker's way to the window: the channel, and the window to wake.
#[derive(Clone)]
struct Poster {
    tx: Sender<Report>,
    /// The window's handle as a number (`HWND` is not `Send`).
    hwnd: isize,
    wake: Arc<AtomicBool>,
}

impl Poster {
    fn send(&self, generation: u64, event: Event, scan: Option<Arc<Scan>>) {
        if self.tx.send(Report { generation, event, scan }).is_err() {
            return;
        }
        if !self.wake.swap(true, Ordering::AcqRel) {
            // SAFETY: posting to a window handle is allowed from any thread; a handle
            // already destroyed only makes the call fail.
            let _ = unsafe { PostMessageW(Some(HWND(self.hwnd as *mut c_void)), WAKE, WPARAM(0), LPARAM(0)) };
        }
    }
}

/// The conversion's `Progress`: every call becomes a report.
struct Reporter {
    poster: Poster,
    generation: u64,
    cancel: Arc<AtomicBool>,
}

impl Progress for Reporter {
    fn file_started(&self, index: usize, of: usize, relative_path: &Path, bytes: u64) {
        let event = Event::FileStarted { index, of, path: relative_path.to_path_buf(), bytes };
        self.poster.send(self.generation, event, None);
    }
    fn file_progress(&self, done_bytes: u64) {
        self.poster.send(self.generation, Event::FileProgress(done_bytes), None);
    }
    fn file_done(&self, in_bytes: u64, out_bytes: u64) {
        self.poster.send(self.generation, Event::FileDone { in_bytes, out_bytes }, None);
    }
    fn message(&self, text: &str) {
        self.poster.send(self.generation, Event::Message(text.to_string()), None);
    }
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
}

struct App {
    hwnd: HWND,
    controls: Vec<HWND>,
    /// Text last set on each control, to set only what changed.
    shown: Vec<String>,
    font: HFONT,
    backend: Arc<dyn Backend>,
    state: State,
    scan: Option<Arc<Scan>>,
    /// Bumped at each change of folders.
    generation: u64,
    poster: Poster,
    rx: Receiver<Report>,
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    close_pending: bool,
    auto_start: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    /// The warning label, for `WM_CTLCOLORSTATIC` (read without the state).
    static WARNING: Cell<isize> = const { Cell::new(0) };
}

/// Runs `f` on the window's state, or returns None while it is held further up the stack.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|cell| {
        let mut guard = cell.try_borrow_mut().ok()?;
        guard.as_mut().map(f)
    })
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

pub fn error_box(text: &str) {
    let text = wide(text);
    // SAFETY: both strings are NUL-terminated and live across the call.
    unsafe { MessageBoxW(None, PCWSTR(text.as_ptr()), w!("darner-convert"), MB_OK | MB_ICONERROR) };
}

fn scale(v: i32, dpi: u32) -> i32 {
    (v as i64 * dpi as i64 / 96) as i32
}

/// The system's message font at `dpi`.
fn message_font(dpi: u32) -> HFONT {
    let mut metrics = NONCLIENTMETRICSW { cbSize: size_of::<NONCLIENTMETRICSW>() as u32, ..Default::default() };
    // SAFETY: `metrics` is a NONCLIENTMETRICSW with its size set, as the call asks.
    let ok = unsafe {
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some(&mut metrics as *mut _ as *mut c_void),
            0,
            dpi,
        )
    };
    if ok.is_err() {
        return HFONT::default();
    }
    // SAFETY: the LOGFONTW was filled by the call above.
    unsafe { CreateFontIndirectW(&metrics.lfMessageFont) }
}

/// Places the controls and sizes the window for `dpi`, in `font`.
fn lay_out(hwnd: HWND, controls: &[HWND], font: HFONT, dpi: u32, at: Option<RECT>) {
    for (control, (_, _, [x, y, cw, ch])) in controls.iter().zip(LAYOUT.iter()) {
        // SAFETY: `control` is a child of this window, alive while the window is.
        unsafe {
            let _ = SetWindowPos(
                *control,
                None,
                scale(*x, dpi),
                scale(*y, dpi),
                scale(*cw, dpi),
                scale(*ch, dpi),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            SendMessageW(*control, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        }
    }
    let mut rect = RECT { left: 0, top: 0, right: scale(CLIENT_W, dpi), bottom: scale(CLIENT_H, dpi) };
    // SAFETY: `rect` is a valid RECT for the call to adjust.
    let _ = unsafe { AdjustWindowRectExForDpi(&mut rect, window_style(), false, WS_EX_CONTROLPARENT, dpi) };
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    // SAFETY: `hwnd` is our own window.
    let _ = unsafe {
        match at {
            Some(r) => SetWindowPos(hwnd, None, r.left, r.top, w, h, SWP_NOZORDER | SWP_NOACTIVATE),
            None => SetWindowPos(hwnd, None, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE),
        }
    };
}

fn window_style() -> WINDOW_STYLE {
    WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX
}

fn set_text(control: HWND, text: &str) {
    let text = wide(text);
    // SAFETY: the string is NUL-terminated and lives across the call.
    let _ = unsafe { SetWindowTextW(control, PCWSTR(text.as_ptr())) };
}

fn get_text(control: HWND) -> String {
    // SAFETY: `control` is a live child window; the buffer is as long as the call is told.
    unsafe {
        let len = GetWindowTextLengthW(control).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = GetWindowTextW(control, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
}

impl App {
    fn control(&self, c: C) -> HWND {
        self.controls[c as usize]
    }

    fn show(&mut self, c: C, text: String) {
        if self.shown[c as usize] != text {
            set_text(self.control(c), &text);
            self.shown[c as usize] = text;
        }
    }

    /// Brings every control in line with the state.
    fn render(&mut self) {
        let s = &self.state;
        let (label, enabled) = state::button(s);
        let editable = state::folders_editable(s);
        let lines = [
            (C::Convert, label.to_string()),
            (C::Found, state::found_line(s)),
            (C::Converted, state::converted_line(s)),
            (C::Space, state::space_line(s)),
            (C::Warning, state::warning_line(s)),
            (C::Current, state::current_line(s)),
            (C::Status, s.status.clone()),
        ];
        let (overall, file) = (state::overall_bar(s), state::file_bar(s));
        for (c, text) in lines {
            self.show(c, text);
        }
        // SAFETY: the controls are live children of this window.
        unsafe {
            let _ = EnableWindow(self.control(C::Convert), enabled);
            for c in [C::InputEdit, C::InputBrowse, C::OutputEdit, C::OutputBrowse] {
                let _ = EnableWindow(self.control(c), editable);
            }
            SendMessageW(self.control(C::Overall), PBM_SETPOS, Some(WPARAM(overall as usize)), None);
            SendMessageW(self.control(C::File), PBM_SETPOS, Some(WPARAM(file as usize)), None);
        }
    }

    fn apply(&mut self, event: Event) {
        let s = std::mem::take(&mut self.state);
        self.state = state::next(s, event);
    }

    /// Takes the folders from the two fields and scans them when they changed.
    fn folders_from_fields(&mut self) {
        let input = PathBuf::from(get_text(self.control(C::InputEdit)).trim());
        let output = PathBuf::from(get_text(self.control(C::OutputEdit)).trim());
        if self.state.phase == Phase::Converting
            || (input == self.state.input && output == self.state.output && self.state.phase != Phase::Start)
        {
            return;
        }
        self.apply(Event::Folders { input, output });
        self.start_scan();
    }

    /// Sets both fields from the state without their change notices acting.
    fn fields_from_state(&mut self) {
        set_text(self.control(C::InputEdit), &self.state.input.display().to_string());
        set_text(self.control(C::OutputEdit), &self.state.output.display().to_string());
    }

    fn start_scan(&mut self) {
        self.generation += 1;
        self.scan = None;
        let (input, output) = (self.state.input.clone(), self.state.output.clone());
        if input.as_os_str().is_empty() || output.as_os_str().is_empty() {
            self.state.status = "Choose the game's folder and an output folder.".into();
            self.render();
            return;
        }
        let (generation, backend, poster) = (self.generation, self.backend.clone(), self.poster.clone());
        let spawned = std::thread::Builder::new().name("darner-convert-scan".into()).spawn(move || {
            let scan = match backend.scan(&input, &output) {
                Ok(scan) => scan,
                Err(why) => return poster.send(generation, Event::ScanFailed(why), None),
            };
            let free = match backend.space(&output) {
                Ok(free) => free,
                Err(why) => {
                    let why = format!("free space of the output folder: {why}");
                    return poster.send(generation, Event::ScanFailed(why), None);
                }
            };
            let (needed, measured) = backend.needed(&scan);
            let blocked = backend.ready().err();
            let event = Event::Scanned { found: Found::of(&scan), free, needed, measured, blocked };
            poster.send(generation, event, Some(Arc::new(scan)));
        });
        if let Err(why) = spawned {
            self.apply(Event::ScanFailed(format!("no scan thread: {why}")));
        }
        self.render();
    }

    fn start_convert(&mut self) {
        let Some(scan) = self.scan.clone() else { return };
        self.apply(Event::Convert);
        if self.state.phase != Phase::Converting {
            return;
        }
        if let Some(old) = self.worker.take() {
            let _ = old.join();
        }
        self.cancel.store(false, Ordering::Release);
        let (input, output) = (self.state.input.clone(), self.state.output.clone());
        let reporter =
            Reporter { poster: self.poster.clone(), generation: self.generation, cancel: self.cancel.clone() };
        let backend = self.backend.clone();
        let spawned = std::thread::Builder::new().name("darner-convert-run".into()).spawn(move || {
            let result = backend.convert(&scan, &input, &output, &reporter);
            let event = match result {
                _ if reporter.cancelled() => Event::Cancelled,
                Ok(totals) => Event::Finished(totals),
                Err(why) => Event::Failed(why),
            };
            reporter.poster.send(reporter.generation, event, None);
        });
        match spawned {
            Ok(handle) => self.worker = Some(handle),
            Err(why) => self.apply(Event::Failed(format!("no conversion thread: {why}"))),
        }
        self.render();
    }

    /// Feeds every waiting report to the state, then repaints once.
    fn drain(&mut self) {
        self.poster.wake.store(false, Ordering::Release);
        let mut ended = false;
        while let Ok(report) = self.rx.try_recv() {
            if report.generation != self.generation {
                continue;
            }
            let first_scan = matches!(report.event, Event::Scanned { .. }) && self.auto_start;
            ended |= matches!(report.event, Event::Finished(_) | Event::Failed(_) | Event::Cancelled);
            if report.scan.is_some() {
                self.scan = report.scan;
            }
            self.apply(report.event);
            if first_scan {
                self.auto_start = false;
                // SAFETY: a timer on our own window.
                unsafe { SetTimer(Some(self.hwnd), TIMER_AUTOSTART, 1000, None) };
            }
        }
        self.render();
        if ended {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            if self.close_pending {
                // SAFETY: our own window, on its own thread.
                let _ = unsafe { DestroyWindow(self.hwnd) };
            } else {
                // What is done and what the output volume has left changed: scan again.
                self.apply(Event::Rescan);
                self.start_scan();
            }
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if !self.font.is_invalid() {
            // SAFETY: the font was made by us and no control uses it any more (they are gone).
            let _ = unsafe { DeleteObject(HGDIOBJ(self.font.0)) };
        }
    }
}

/// Opens the system's folder picker at `start`; None when it is cancelled.
fn pick_folder(owner: HWND, title: &str, start: &Path) -> Option<PathBuf> {
    // SAFETY: COM is initialised on this thread (`run`); every pointer handed over lives
    // across its call, and the returned path is freed with the COM allocator it came from.
    unsafe {
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let options = dialog.GetOptions().ok()?;
        dialog.SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM).ok()?;
        let title = wide(title);
        let _ = dialog.SetTitle(PCWSTR(title.as_ptr()));
        if start.is_dir() {
            let start = wide(&start.display().to_string());
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(start.as_ptr()), None) {
                let _ = dialog.SetFolder(&item);
            }
        }
        dialog.Show(Some(owner)).ok()?;
        let name = dialog.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok().map(PathBuf::from);
        CoTaskMemFree(Some(name.0 as *const c_void));
        path
    }
}

/// The Browse button `c` was pressed: picker first (with the state released), then the field.
fn browse(c: C) {
    let Some((hwnd, start)) = with_app(|app| {
        let start = if matches!(c, C::InputBrowse) { &app.state.input } else { &app.state.output };
        (app.hwnd, start.clone())
    }) else {
        return;
    };
    let title = if matches!(c, C::InputBrowse) { "The game's folder" } else { "Folder for the converted data" };
    let Some(picked) = pick_folder(hwnd, title, &start) else { return };
    with_app(|app| {
        let field = if matches!(c, C::InputBrowse) { C::InputEdit } else { C::OutputEdit };
        set_text(app.control(field), &picked.display().to_string());
        app.folders_from_fields();
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let handled = match msg {
        WAKE => with_app(|app| app.drain()).is_some(),
        WM_COMMAND => {
            let (id, code) = (wparam.0 & 0xffff, ((wparam.0 >> 16) & 0xffff) as u32);
            match id.checked_sub(100) {
                Some(i) if i == C::Convert as usize => with_app(|app| {
                    if app.state.phase == Phase::Converting {
                        app.cancel.store(true, Ordering::Release);
                        app.apply(Event::Cancel);
                        app.render();
                    } else {
                        app.start_convert();
                    }
                })
                .is_some(),
                Some(i) if i == C::InputBrowse as usize => {
                    browse(C::InputBrowse);
                    true
                }
                Some(i) if i == C::OutputBrowse as usize => {
                    browse(C::OutputBrowse);
                    true
                }
                Some(i) if (i == C::InputEdit as usize || i == C::OutputEdit as usize) && code == EN_CHANGE => {
                    // SAFETY: a timer on our own window.
                    with_app(|_| unsafe { SetTimer(Some(hwnd), TIMER_RESCAN, RESCAN_MS, None) }).is_some()
                }
                _ => false,
            }
        }
        WM_TIMER => match wparam.0 {
            TIMER_RESCAN => {
                // SAFETY: our own timer.
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_RESCAN) };
                with_app(|app| app.folders_from_fields()).is_some()
            }
            TIMER_AUTOSTART => {
                // SAFETY: our own timer.
                let _ = unsafe { KillTimer(Some(hwnd), TIMER_AUTOSTART) };
                with_app(|app| app.start_convert()).is_some()
            }
            TIMER_EXIT => {
                // SAFETY: our own timer and window.
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_EXIT);
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                true
            }
            _ => false,
        },
        WM_CLOSE => {
            let wait = with_app(|app| {
                if app.state.phase != Phase::Converting {
                    return false;
                }
                app.close_pending = true;
                app.cancel.store(true, Ordering::Release);
                app.apply(Event::Cancel);
                app.render();
                true
            });
            if wait != Some(true) {
                // SAFETY: our own window, on its own thread.
                let _ = unsafe { DestroyWindow(hwnd) };
            }
            true
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            true
        }
        WM_DPICHANGED => {
            let dpi = (wparam.0 & 0xffff) as u32;
            // SAFETY: for this message `lparam` points at the suggested window RECT.
            let at = unsafe { *(lparam.0 as *const RECT) };
            with_app(|app| {
                let old = app.font;
                app.font = message_font(dpi);
                lay_out(hwnd, &app.controls, app.font, dpi, Some(at));
                if !old.is_invalid() {
                    // SAFETY: the controls were just given the new font.
                    let _ = unsafe { DeleteObject(HGDIOBJ(old.0)) };
                }
            })
            .is_some()
        }
        WM_CTLCOLORSTATIC if lparam.0 == WARNING.with(|w| w.get()) => {
            let hdc = HDC(wparam.0 as *mut c_void);
            // SAFETY: `hdc` is the label's device context for this paint.
            let brush = unsafe {
                SetTextColor(hdc, COLORREF(0x0000_00c0));
                SetBkMode(hdc, TRANSPARENT);
                GetSysColorBrush(COLOR_BTNFACE)
            };
            return LRESULT(brush.0 as isize);
        }
        _ => false,
    };
    if handled {
        LRESULT(0)
    } else {
        // SAFETY: the arguments are the ones this procedure was called with.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }
}

/// Opens the window and runs it until it is closed.
pub fn run(backend: Arc<dyn Backend>, run: Run) -> Result<(), String> {
    // SAFETY: process and thread set-up calls with valid arguments, made once on the
    // thread that owns the window.
    let instance = unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_PROGRESS_CLASS | ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);
        HINSTANCE(GetModuleHandleW(None).map_err(|e| e.to_string())?.0)
    };
    let class = w!("DarnerConvert");
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wndproc),
        hInstance: instance,
        // SAFETY: a system cursor.
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        hbrBackground: HBRUSH((COLOR_BTNFACE.0 + 1) as usize as *mut c_void),
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: `wc` is complete and its strings are static.
    if unsafe { RegisterClassExW(&wc) } == 0 {
        return Err("the window class could not be registered".into());
    }
    // SAFETY: the class is registered; the window is sized in `lay_out`.
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_CONTROLPARENT,
            class,
            w!("Convert streaming data to GDeflate"),
            window_style(),
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CLIENT_W,
            CLIENT_H,
            None,
            None,
            Some(instance),
            None,
        )
    }
    .map_err(|e| format!("the window could not be made: {e}"))?;
    let mut controls = Vec::with_capacity(LAYOUT.len());
    for (i, (kind, text, _)) in LAYOUT.iter().enumerate() {
        let (class, style, ex) = match kind {
            Kind::Label => (w!("STATIC"), SS_LEFT.0 | SS_ENDELLIPSIS.0 | SS_NOPREFIX.0, WINDOW_EX_STYLE(0)),
            Kind::Warning => (w!("STATIC"), SS_LEFT.0 | SS_NOPREFIX.0, WINDOW_EX_STYLE(0)),
            Kind::Edit => (w!("EDIT"), WS_TABSTOP.0 | ES_AUTOHSCROLL as u32, WS_EX_CLIENTEDGE),
            Kind::Button => (w!("BUTTON"), WS_TABSTOP.0 | BS_PUSHBUTTON as u32, WINDOW_EX_STYLE(0)),
            Kind::Bar => (PROGRESS_CLASSW, PBS_SMOOTH, WINDOW_EX_STYLE(0)),
        };
        let text = wide(text);
        // SAFETY: a child of our window with a static class name and a live text.
        let control = unsafe {
            CreateWindowExW(
                ex,
                class,
                PCWSTR(text.as_ptr()),
                WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | style),
                0,
                0,
                0,
                0,
                Some(hwnd),
                Some(HMENU((100 + i) as *mut c_void)),
                Some(instance),
                None,
            )
        }
        .map_err(|e| format!("a control could not be made: {e}"))?;
        if *kind == Kind::Bar {
            // SAFETY: a progress bar we just made.
            unsafe { SendMessageW(control, PBM_SETRANGE32, Some(WPARAM(0)), Some(LPARAM(BAR as isize))) };
        }
        if *kind == Kind::Warning {
            WARNING.with(|w| w.set(control.0 as isize));
        }
        controls.push(control);
    }
    // SAFETY: our own window.
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
    let font = message_font(dpi);
    lay_out(hwnd, &controls, font, dpi, None);

    let (tx, rx) = channel();
    let poster = Poster { tx, hwnd: hwnd.0 as isize, wake: Arc::new(AtomicBool::new(false)) };
    let app = App {
        hwnd,
        shown: LAYOUT.iter().map(|(_, text, _)| text.to_string()).collect(),
        controls,
        font,
        backend,
        state: State::default(),
        scan: None,
        generation: 0,
        poster,
        rx,
        cancel: Arc::new(AtomicBool::new(false)),
        worker: None,
        close_pending: false,
        auto_start: run.auto_start,
    };
    APP.with(|cell| *cell.borrow_mut() = Some(app));

    with_app(|app| {
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
        if let Some(found) = exe_dir.and_then(|dir| app.backend.detect(&dir)) {
            app.apply(Event::Detected { input: found.input, output: found.output });
            app.fields_from_state();
            app.start_scan();
        }
        app.render();
    });
    if let Some(ms) = run.exit_after_ms {
        // SAFETY: a timer on our own window.
        unsafe { SetTimer(Some(hwnd), TIMER_EXIT, ms, None) };
    }
    // SAFETY: our own window, shown once.
    let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };

    let mut msg = MSG::default();
    // SAFETY: the usual message loop on the window's thread.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            if !IsDialogMessageW(hwnd, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    let app = APP.with(|cell| cell.borrow_mut().take());
    if let Some(mut app) = app {
        app.cancel.store(true, Ordering::Release);
        if let Some(worker) = app.worker.take() {
            let _ = worker.join();
        }
    }
    Ok(())
}
