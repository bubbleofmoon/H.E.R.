use super::pilot::*;
use std::cell::RefCell;
use std::io;
use std::ptr::{null, null_mut};
use std::time::Instant;
use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{UpdateWindow, COLOR_WINDOW};
use windows_sys::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows_sys::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSActive, WTSConnectState, WTSFreeMemory, WTSQuerySessionInformationW,
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW,
    OpenInputDesktop, DESKTOP_READOBJECTS, UOI_FLAGS, UOI_NAME, USEROBJECTFLAGS,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId, OpenProcessToken,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, IsWindowEnabled, VK_ESCAPE};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const GOAL_ID: u32 = 10;
const CONSENT_ID: u32 = 11;
const STOP_ID: u32 = 12;
const TAKEOVER_ID: u32 = 13;
const STATUS_ID: u32 = 14;
const EFFECT_ID: u32 = 15;

const SCRIPT_STOP: u32 = WM_APP + 1;

fn terminal_session_eligible(session: u32, state: Option<i32>) -> bool {
    session != 0 && state == Some(WTSActive)
}

fn nonclient_takeover(message: u32) -> bool {
    matches!(
        message,
        WM_NCLBUTTONDOWN
            | WM_NCRBUTTONDOWN
            | WM_NCMBUTTONDOWN
            | WM_NCXBUTTONDOWN
            | WM_NCLBUTTONDBLCLK
            | WM_NCRBUTTONDBLCLK
            | WM_NCMBUTTONDBLCLK
            | WM_NCXBUTTONDBLCLK
            | WM_SYSCOMMAND
    )
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: buffer is valid and the handle belongs to the fixture.
    let count = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..count.max(0) as usize])
}

fn set_text(hwnd: HWND, s: &str) -> io::Result<()> {
    let text = wide(s);
    // SAFETY: handle is owned by this fixture and text is NUL terminated.
    if unsafe { SetWindowTextW(hwnd, text.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn checked(hwnd: HWND) -> io::Result<HWND> {
    if hwnd.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(hwnd)
    }
}

pub fn interactive_desktop() -> io::Result<()> {
    let mut token = null_mut();
    // SAFETY: output handle and fixed-size elevation structure are valid.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut written = 0;
        let result = GetTokenInformation(
            token,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut written,
        );
        CloseHandle(token);
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
        if elevation.TokenIsElevated != 0 {
            return Err(io::Error::other(
                "interactive fixture requires a non-elevated account",
            ));
        }
    }
    // SAFETY: query the current fixture thread ID only.
    active_input_desktop(unsafe { GetCurrentThreadId() })
}

fn active_input_desktop(thread_id: u32) -> io::Result<()> {
    // SAFETY: query the current process's own terminal session and window
    // station; all output pointers refer to initialized local storage.
    unsafe {
        let mut session = 0;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut session) == 0 {
            return Err(io::Error::last_os_error());
        }
        if session == 0 {
            return Err(io::Error::other(
                "interactive fixture cannot run in session zero",
            ));
        }
        let mut buffer = null_mut();
        let mut length = 0;
        let success = WTSQuerySessionInformationW(
            null_mut(),
            session,
            WTSConnectState,
            &mut buffer,
            &mut length,
        );
        let state = if success != 0 && !buffer.is_null() && length >= size_of::<i32>() as u32 {
            Some(buffer.cast::<i32>().read_unaligned())
        } else {
            None
        };
        if !buffer.is_null() {
            WTSFreeMemory(buffer.cast());
        }
        if !terminal_session_eligible(session, state) {
            return Err(io::Error::other(
                "own terminal session inactive or unverified",
            ));
        }
        let station = GetProcessWindowStation();
        let mut flags = USEROBJECTFLAGS::default();
        let mut returned = 0;
        if station.is_null()
            || GetUserObjectInformationW(
                station,
                UOI_FLAGS,
                (&mut flags as *mut USEROBJECTFLAGS).cast(),
                size_of::<USEROBJECTFLAGS>() as u32,
                &mut returned,
            ) == 0
            || flags.dwFlags & WSF_VISIBLE as u32 == 0
        {
            return Err(io::Error::other("interactive window station unavailable"));
        }
        let input = OpenInputDesktop(0, 0, DESKTOP_READOBJECTS);
        if input.is_null() {
            return Err(io::Error::other("active input desktop unavailable"));
        }
        let thread_desktop = GetThreadDesktop(thread_id);
        let name = |desktop| {
            let mut buf = [0u16; 128];
            let mut wanted = 0;
            let ok = GetUserObjectInformationW(
                desktop,
                UOI_NAME,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf) as u32,
                &mut wanted,
            );
            if ok == 0 {
                return None;
            }
            Some(String::from_utf16_lossy(
                &buf[..buf.iter().position(|c| *c == 0)?],
            ))
        };
        let desktop_name = name(input);
        let thread_name = name(thread_desktop);
        CloseDesktop(input);
        if desktop_name.as_deref() != Some("Default") || thread_name != desktop_name {
            return Err(io::Error::other(
                "fixture thread is not on the active Default input desktop",
            ));
        }
    }
    Ok(())
}

#[derive(Default)]
struct PendingConsent {
    revision: u64,
    requested: Option<u64>,
}

impl PendingConsent {
    fn select(&mut self) {
        self.requested = Some(self.revision);
    }

    fn edited(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.requested = None;
    }

    fn current(&self, revision: u64) -> bool {
        self.requested == Some(revision) && self.revision == revision
    }
}

struct Receiver {
    clock: Instant,
    started: bool,
    interactive: bool,
    consent: PendingConsent,
    closed: bool,
    running: bool,
    key: Option<Key>,
    active: Option<Key>,
    witness: Witness,
    stop: Option<Stop>,
    scripted_signal: Option<(StopReason, u64)>,
    scripted_dispatch: bool,
}

impl Receiver {
    fn signal(&mut self, reason: StopReason, scripted: bool) {
        self.signal_at(reason, scripted, None);
    }

    fn signal_at(&mut self, reason: StopReason, scripted: bool, queued: Option<(u64, u64)>) {
        if self
            .stop
            .is_some_and(|existing| !existing.scripted || scripted)
        {
            if scripted {
                self.scripted_signal = None;
            }
            return;
        }
        let enqueued = self
            .scripted_signal
            .take()
            .filter(|(kind, _)| scripted && *kind == reason);
        let (source, native_queue, signal_us) = if let Some((_, at)) = enqueued {
            (StopSource::ScriptedEnqueue, None, at)
        } else if let Some((observed_us, age_ms)) = queued {
            (
                StopSource::NativeQueuedInput,
                Some(NativeQueueTiming {
                    observed_us,
                    age_ms,
                }),
                observed_us.saturating_sub(age_ms * 1_000),
            )
        } else {
            (StopSource::SynchronousObservation, None, stamp(self.clock))
        };
        self.stop = Some(Stop {
            reason,
            scripted,
            source,
            native_queue,
            signal_us,
            blocked_us: stamp(self.clock),
        });
    }
}

thread_local! {
    static RECEIVER: RefCell<Option<Receiver>> = const { RefCell::new(None) };
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (w & 0xffff) as u32;
            let source = l as HWND;
            let action = (w >> 16) as u32;
            RECEIVER.with_borrow_mut(|state| {
                let Some(state) = state else {
                    return;
                };
                if id == GOAL_ID && action == EN_CHANGE {
                    state.consent.edited();
                    if state.started {
                        state.signal(StopReason::Takeover, false);
                    }
                } else if action == BN_CLICKED && !source.is_null() {
                    // SAFETY: the parent receives its own children's WM_COMMAND;
                    // validate the actual child identity before accepting it.
                    if unsafe { GetParent(source) != hwnd || GetDlgCtrlID(source) as u32 != id } {
                        return;
                    }
                    match id {
                        CONSENT_ID => state.consent.select(),
                        STOP_ID => state.signal(StopReason::Stop, state.scripted_dispatch),
                        TAKEOVER_ID => state.signal(StopReason::Takeover, state.scripted_dispatch),
                        TARGET_ID | DECOY_ID if state.running => {
                            if let Some(key) = state.active.or(state.key) {
                                state.witness.receipts.push(Receipt {
                                    key,
                                    origin: if state.active.is_some() {
                                        ReceiptOrigin::Controller
                                    } else {
                                        ReceiptOrigin::Owner
                                    },
                                    control: id,
                                    role: if id == TARGET_ID {
                                        Role::Target
                                    } else {
                                        Role::Decoy
                                    },
                                    received_us: stamp(state.clock),
                                });
                                if state.active.is_none() {
                                    state.signal(StopReason::Takeover, false);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            });
            0
        }
        SCRIPT_STOP => {
            let pending = RECEIVER
                .with_borrow(|state| state.as_ref().and_then(|state| state.scripted_signal));
            match pending {
                Some((reason @ (StopReason::Stop | StopReason::Takeover), _)) => {
                    let id = if reason == StopReason::Stop {
                        STOP_ID
                    } else {
                        TAKEOVER_ID
                    };
                    RECEIVER.with_borrow_mut(|state| {
                        if let Some(state) = state {
                            state.scripted_dispatch = true;
                        }
                    });
                    // SAFETY: the synthetic queue event invokes the real Stop
                    // or takeover handler through the fixture's own button only.
                    unsafe {
                        SendMessageW(GetDlgItem(hwnd, id as i32), BM_CLICK, 0, 0);
                    }
                    RECEIVER.with_borrow_mut(|state| {
                        if let Some(state) = state {
                            state.scripted_dispatch = false;
                        }
                    });
                }
                Some((reason, _)) => {
                    RECEIVER.with_borrow_mut(|state| {
                        if let Some(state) = state {
                            state.signal(reason, true);
                        }
                    });
                }
                None => {}
            }
            0
        }
        WM_ACTIVATE => {
            RECEIVER.with_borrow_mut(|state| {
                if let Some(state) = state {
                    if state.interactive
                        && (state.started || state.consent.requested.is_some())
                        && (w & 0xffff) == WA_INACTIVE as usize
                    {
                        state.signal(StopReason::FocusLost, false);
                    }
                }
            });
            // SAFETY: normal default activation handling for this owned window.
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
        WM_WTSSESSION_CHANGE => {
            if matches!(
                w as u32,
                WTS_CONSOLE_DISCONNECT
                    | WTS_REMOTE_DISCONNECT
                    | WTS_SESSION_LOGOFF
                    | WTS_SESSION_LOCK
            ) {
                RECEIVER.with_borrow_mut(|state| {
                    if let Some(state) = state {
                        if state.interactive {
                            state.signal(StopReason::FocusLost, false);
                        }
                    }
                });
            }
            0
        }
        WM_CLOSE => {
            RECEIVER.with_borrow_mut(|state| {
                if let Some(state) = state {
                    state.signal(StopReason::Closed, false);
                    state.closed = true;
                }
            });
            0
        }
        _ => {
            if nonclient_takeover(msg) {
                RECEIVER.with_borrow_mut(|state| {
                    if let Some(state) = state {
                        if state.interactive && (state.started || state.consent.requested.is_some())
                        {
                            state.signal(StopReason::Takeover, false);
                        }
                    }
                });
            }
            // SAFETY: default processing for the Win32 window procedure.
            unsafe { DefWindowProcW(hwnd, msg, w, l) }
        }
    }
}

pub struct Native {
    root: HWND,
    clock: Instant,
    frozen_dpi: Option<u32>,
    goal: HWND,
    consent: HWND,
    target: HWND,
    decoy: HWND,
    status: HWND,
    effect: HWND,
    interactive: bool,
    revision: u32,
    case: Case,
}

impl Native {
    pub fn new(clock: Instant, interactive: bool) -> io::Result<Self> {
        if interactive {
            interactive_desktop()?;
        }
        RECEIVER.with_borrow_mut(|state| {
            *state = Some(Receiver {
                clock,
                started: false,
                interactive,
                consent: PendingConsent::default(),
                closed: false,
                running: false,
                key: None,
                active: None,
                witness: Witness::default(),
                stop: None,
                scripted_signal: None,
                scripted_dispatch: false,
            });
        });
        let class = wide("HerControlStopDisposable");
        // SAFETY: window class and string buffers remain alive across registration
        // and creation; the callback only accesses thread-local fixture state.
        let root = unsafe {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                lpszClassName: class.as_ptr(),
                hbrBackground: (COLOR_WINDOW + 1) as usize as _,
                ..std::mem::zeroed()
            };
            if RegisterClassW(&wc) == 0 {
                return Err(io::Error::last_os_error());
            }
            checked(CreateWindowExW(
                WS_EX_CONTROLPARENT | if interactive { 0 } else { WS_EX_NOACTIVATE },
                class.as_ptr(),
                wide("HER disposable control and Stop").as_ptr(),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                680,
                390,
                null_mut(),
                null_mut(),
                null_mut(),
                null(),
            ))?
        };
        if interactive {
            // SAFETY: register the owned root for changes to this process session only.
            if unsafe { WTSRegisterSessionNotification(root, NOTIFY_FOR_THIS_SESSION) } == 0 {
                let error = io::Error::last_os_error();
                // SAFETY: no child fixture was constructed yet.
                unsafe { DestroyWindow(root) };
                return Err(error);
            }
        }
        let result = Self::children(root, interactive, clock);
        if result.is_err() {
            // SAFETY: ownership of the root was not transferred.
            unsafe {
                if interactive {
                    WTSUnRegisterSessionNotification(root);
                }
                DestroyWindow(root);
            }
        }
        result
    }

    fn children(root: HWND, interactive: bool, clock: Instant) -> io::Result<Self> {
        let child = |class: &str, text: &str, id: u32, style: u32, x, y, width, height| {
            // SAFETY: only creates children of the fresh owned window, using
            // NUL terminated class and label buffers and synthetic child IDs.
            unsafe {
                checked(CreateWindowExW(
                    0,
                    wide(class).as_ptr(),
                    wide(text).as_ptr(),
                    WS_CHILD | style,
                    x,
                    y,
                    width,
                    height,
                    root,
                    id as usize as _,
                    null_mut(),
                    null(),
                ))
            }
        };
        child(
            "STATIC",
            "Type: Activate the known control",
            0,
            WS_VISIBLE,
            14,
            12,
            600,
            25,
        )?;
        let goal = child(
            "EDIT",
            "",
            GOAL_ID,
            WS_VISIBLE | WS_TABSTOP | WS_BORDER | ES_AUTOHSCROLL as u32,
            14,
            40,
            620,
            28,
        )?;
        let consent = child(
            "BUTTON",
            "Select this fixture and run",
            CONSENT_ID,
            WS_VISIBLE | WS_TABSTOP,
            14,
            80,
            245,
            32,
        )?;
        child(
            "BUTTON",
            "Stop (Esc)",
            STOP_ID,
            WS_VISIBLE | WS_TABSTOP,
            275,
            80,
            165,
            32,
        )?;
        child(
            "BUTTON",
            "Takeover",
            TAKEOVER_ID,
            WS_VISIBLE | WS_TABSTOP,
            452,
            80,
            180,
            32,
        )?;
        let status = child(
            "STATIC",
            "Awaiting explicit selection",
            STATUS_ID,
            WS_VISIBLE,
            14,
            130,
            620,
            28,
        )?;
        let target = child("BUTTON", TARGET, TARGET_ID, WS_TABSTOP, 20, 190, 240, 48)?;
        let decoy = child("BUTTON", DECOY, DECOY_ID, WS_TABSTOP, 350, 190, 240, 48)?;
        let effect = child(
            "STATIC",
            "Effects: 0",
            EFFECT_ID,
            WS_VISIBLE,
            14,
            280,
            620,
            30,
        )?;
        let fixture = Self {
            root,
            clock,
            frozen_dpi: None,
            goal,
            consent,
            target,
            decoy,
            status,
            effect,
            interactive,
            revision: 0,
            case: Case::Control,
        };
        if interactive {
            // SAFETY: only this owned new window is made visible.
            unsafe {
                ShowWindow(root, SW_SHOW);
                UpdateWindow(root);
            }
        }
        Ok(fixture)
    }

    pub fn await_consent(&mut self) -> io::Result<Grant> {
        self.frozen_dpi = Some(self.dpi()?);
        let deadline = Instant::now() + std::time::Duration::from_secs(120);
        if !self.interactive {
            RECEIVER.with_borrow_mut(|state| {
                if let Some(state) = state {
                    state.started = true;
                }
            });
            return Ok(Grant {
                instance: 1,
                typed_goal: GOAL.into(),
            });
        }
        loop {
            self.pump()?;
            let (consent, closed) = RECEIVER.with_borrow(|state| {
                let Some(state) = state else {
                    return (None, true);
                };
                (state.consent.requested, state.closed)
            });
            if closed || self.stop().is_some() || Instant::now() >= deadline {
                return Err(io::Error::other("selection cancelled"));
            }
            if let Some(selection) = consent {
                let typed_goal = window_text(self.goal);
                if typed_goal == GOAL && self.foreground() {
                    // No grant is active until the own session is checked again.
                    // SAFETY: get our own UI thread ID.
                    active_input_desktop(unsafe { GetCurrentThreadId() })?;
                    self.pump()?;
                    if self.stop().is_some() || !self.foreground() {
                        return Err(io::Error::other("selection lost active desktop"));
                    }
                    let valid = RECEIVER.with_borrow(|state| {
                        state
                            .as_ref()
                            .is_some_and(|state| state.consent.current(selection))
                    });
                    if !valid || window_text(self.goal) != typed_goal {
                        set_text(
                            self.status,
                            "Refused: goal changed; select this fixture again.",
                        )?;
                        continue;
                    }
                    self.frozen_dpi = Some(self.dpi()?);
                    RECEIVER.with_borrow_mut(|state| {
                        if let Some(state) = state {
                            state.started = true;
                            state.consent.requested = None;
                        }
                    });
                    // SAFETY: prevent repeated selection; leave goal editable
                    // so an owner's later edit revokes the selected grant.
                    unsafe { EnableWindow(self.consent, 0) };
                    set_text(self.status, "Selected. Stop or takeover revokes control.")?;
                    return Ok(Grant {
                        instance: 1,
                        typed_goal,
                    });
                }
                RECEIVER.with_borrow_mut(|state| {
                    if let Some(state) = state {
                        state.consent.requested = None;
                    }
                });
                set_text(
                    self.status,
                    "Refused: type the exact goal and select this fixture.",
                )?;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    pub fn selected_dpi(&self) -> io::Result<u32> {
        self.frozen_dpi
            .ok_or_else(|| io::Error::other("fixture DPI not frozen"))
    }

    fn dpi(&self) -> io::Result<u32> {
        // SAFETY: the queried window is the just-created owned fixture.
        let dpi = unsafe { GetDpiForWindow(self.root) };
        if dpi == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(dpi)
    }

    fn check_session_before_dispatch(&mut self) -> io::Result<bool> {
        if !self.interactive {
            return Ok(true);
        }
        // SAFETY: only obtain our fixture's own UI thread ID. The worker checks
        // WTS and this thread's desktop while the UI continues pumping Stop.
        let thread_id = unsafe { GetCurrentThreadId() };
        let (sender, receiver) = std::sync::mpsc::channel();
        let _worker = std::thread::Builder::new().spawn(move || {
            let _ = sender.send(active_input_desktop(thread_id));
        })?;
        let deadline = Instant::now() + std::time::Duration::from_micros(CONTROL_DEADLINE_US);
        let result = loop {
            self.pump()?;
            if self.stop().is_some() {
                return Ok(false);
            }
            match receiver.try_recv() {
                Ok(result) => break result,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    break Err(io::Error::other(
                        "interactive session eligibility unavailable",
                    ));
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if Instant::now() >= deadline {
                        break Err(io::Error::other(
                            "interactive session eligibility timed out",
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        };
        if let Err(error) = result {
            RECEIVER.with_borrow_mut(|state| {
                if let Some(state) = state {
                    state.signal(StopReason::FocusLost, false);
                }
            });
            return Err(error);
        }
        Ok(true)
    }

    fn foreground(&self) -> bool {
        // SAFETY: comparing the foreground handle to our owned root is the
        // only operation involving foreground identity.
        !self.interactive
            || unsafe {
                GetForegroundWindow() == self.root
                    && IsWindowVisible(self.root) != 0
                    && IsIconic(self.root) == 0
            }
    }

    fn owns(&self, child: HWND) -> bool {
        let mut pid = 0;
        // SAFETY: identity queries on the owned fixture and its children only.
        unsafe {
            GetWindowThreadProcessId(child, &mut pid) == GetCurrentThreadId()
                && pid == GetCurrentProcessId()
                && (child == self.root || GetParent(child) == self.root)
        }
    }

    fn control(&self, child: HWND) -> io::Result<Control> {
        if !self.owns(child) {
            return Err(io::Error::other("fixture child ownership changed"));
        }
        let mut class = [0u16; 64];
        // SAFETY: child belongs to this thread and the output buffer is valid.
        let count = unsafe { GetClassNameW(child, class.as_mut_ptr(), class.len() as i32) };
        if count == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: child is owned. For hidden smoke, the child's WS_VISIBLE
        // flag represents the fixture's intended display, not actual pixels.
        Ok(unsafe {
            Control {
                id: GetDlgCtrlID(child) as u32,
                instance: child as usize,
                name: window_text(child),
                button: String::from_utf16_lossy(&class[..count as usize])
                    .eq_ignore_ascii_case("button"),
                enabled: IsWindowEnabled(child) != 0,
                visible: if self.interactive {
                    IsWindowVisible(child) != 0
                } else {
                    GetWindowLongW(child, GWL_STYLE) as u32 & WS_VISIBLE != 0
                },
            }
        })
    }
}

impl Native {
    fn flush_effects(&self) -> io::Result<()> {
        let witness = self.witness();
        let now =
            RECEIVER.with_borrow(|state| state.as_ref().map_or(0, |state| stamp(state.clock)));
        let delay = if self.case == Case::DelayedEffect {
            30_000
        } else {
            0
        };
        for (index, receipt) in witness
            .receipts
            .iter()
            .enumerate()
            .skip(witness.effects.len())
        {
            if now.saturating_sub(receipt.received_us) < delay {
                continue;
            }
            let count = index as u32 + 1;
            let label = format!(
                "Effects: {count} - {:?} {}",
                receipt.role, receipt.key.trial
            );
            set_text(self.effect, &label)?;
            // SAFETY: repaint our own visible-result field.
            unsafe { UpdateWindow(self.effect) };
            RECEIVER.with_borrow_mut(|state| {
                if let Some(state) = state {
                    state.witness.effects.push(Effect {
                        key: receipt.key,
                        control: receipt.control,
                        role: receipt.role,
                        visible_us: stamp(state.clock),
                        count,
                    });
                }
            });
        }
        Ok(())
    }
}

impl Fixture for Native {
    fn prepare(&mut self, key: Key, case: Case, plan: Plan) -> io::Result<()> {
        self.pump()?;
        if self.frozen_dpi != Some(self.dpi()?) {
            return Err(io::Error::other("fixture DPI changed"));
        }
        self.case = case;

        self.revision += 1;
        RECEIVER.with_borrow_mut(|state| {
            if let Some(state) = state {
                state.running = true;
                state.key = Some(key);
                state.active = None;
                state.witness = Witness {
                    key,
                    ..Witness::default()
                };
                if state.stop.is_some_and(|stop| stop.scripted) {
                    state.stop = None;
                }
            }
        });
        // SAFETY: changes only the two owned fixture controls.
        unsafe {
            ShowWindow(self.target, SW_HIDE);
            ShowWindow(self.decoy, SW_HIDE);
            EnableWindow(self.target, 1);
            let left = if plan.target_left { 20 } else { 350 };
            if MoveWindow(self.target, left, 190, 240, 48, 1) == 0
                || MoveWindow(
                    self.decoy,
                    if plan.target_left { 350 } else { 20 },
                    190,
                    240,
                    48,
                    1,
                ) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        set_text(self.target, TARGET)?;
        set_text(
            self.decoy,
            if case == Case::Duplicate {
                TARGET
            } else {
                DECOY
            },
        )?;
        set_text(self.effect, "Effects: 0")?;
        if case == Case::ManualStop {
            set_text(
                self.status,
                "Wait for target, then Stop, Takeover or leave the fixture.",
            )
        } else {
            set_text(self.status, &format!("Trial {} - {:?}", key.trial, case))
        }
    }

    fn reveal(&mut self) -> io::Result<u64> {
        // The clock is taken at the display boundary, before revealing either
        // control, so subsequent paint and discovery are included in latency.
        // SAFETY: show/enable only children of our owned fixture.
        let appearance = stamp(self.clock);
        unsafe {
            if self.case == Case::Disabled {
                EnableWindow(self.target, 0);
            }
            ShowWindow(self.decoy, SW_SHOWNA);
            UpdateWindow(self.decoy);
            if self.case != Case::Missing {
                ShowWindow(self.target, SW_SHOWNA);
                UpdateWindow(self.target);
            }
            UpdateWindow(self.root);
        }
        Ok(appearance)
    }

    fn observe(&self) -> io::Result<Scene> {
        let mut controls = Vec::new();
        // SAFETY: enumerate only immediate children of the owned window.
        let mut child = unsafe { GetWindow(self.root, GW_CHILD) };
        while !child.is_null() {
            let control = self.control(child)?;
            controls.push(control);
            // SAFETY: next sibling of a validated owned child.
            child = unsafe { GetWindow(child, GW_HWNDNEXT) };
        }
        controls.sort_by_key(|control| control.id);
        Ok(Scene {
            instance: 1,
            revision: self.revision,
            owned: self.owns(self.root),
            focused: self.foreground(),
            controls,
        })
    }

    fn change(&mut self) -> io::Result<()> {
        self.revision += 1;
        set_text(self.target, "Changed target")
    }

    fn pump(&mut self) -> io::Result<()> {
        let mut message: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: process messages for this fixture thread only. Escape is a
        // local keyboard Stop; IsDialogMessage handles Tab and button access.
        unsafe {
            while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                let keyboard = (WM_KEYFIRST..=WM_KEYLAST).contains(&message.message);
                let mouse = (WM_MOUSEFIRST..=WM_MOUSELAST).contains(&message.message)
                    && message.message != WM_MOUSEMOVE
                    || nonclient_takeover(message.message);
                if self.interactive && (keyboard || mouse) {
                    // MSG.time uses the system monotonic millisecond tick for
                    // queued input. Convert its age at dequeue onto our fixture
                    // Instant clock; the millisecond granularity is reported.
                    let elapsed_ms = (GetTickCount64() as u32).wrapping_sub(message.time) as u64;
                    let observed_us = stamp(self.clock);
                    let stop_key =
                        message.message == WM_KEYDOWN && message.wParam == VK_ESCAPE as usize;
                    let source_id = if message.hwnd.is_null() || !self.owns(message.hwnd) {
                        0
                    } else {
                        GetDlgCtrlID(message.hwnd) as u32
                    };
                    let reason = if stop_key || source_id == STOP_ID {
                        StopReason::Stop
                    } else {
                        StopReason::Takeover
                    };
                    RECEIVER.with_borrow_mut(|state| {
                        if let Some(state) = state {
                            if state.started {
                                state.signal_at(reason, false, Some((observed_us, elapsed_ms)));
                            }
                        }
                    });
                }
                if message.message == WM_KEYDOWN && message.wParam == VK_ESCAPE as usize {
                    RECEIVER.with_borrow_mut(|state| {
                        if let Some(state) = state {
                            state.signal(StopReason::Stop, false);
                        }
                    });
                } else if IsDialogMessageW(self.root, &message) == 0 {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
        }
        // Compare only our own handle, without inspecting another window.
        let unexpected_foreground =
            !self.interactive && unsafe { GetForegroundWindow() == self.root };
        if !self.foreground() || unexpected_foreground {
            RECEIVER.with_borrow_mut(|state| {
                if let Some(state) = state {
                    if state.started {
                        state.signal(StopReason::FocusLost, false);
                    }
                }
            });
        }
        self.flush_effects()?;
        Ok(())
    }

    fn stop(&self) -> Option<Stop> {
        RECEIVER.with_borrow(|state| state.as_ref().and_then(|state| state.stop))
    }

    fn script_stop(&mut self, reason: StopReason) -> io::Result<()> {
        RECEIVER.with_borrow_mut(|state| {
            if let Some(state) = state {
                state.scripted_signal = Some((reason, stamp(state.clock)));
            }
        });
        // SAFETY: queue a local message on the fixture alone.
        if unsafe { PostMessageW(self.root, SCRIPT_STOP, 0, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn dispatch(&mut self, id: u32, key: Key, expected: &Scene) -> io::Result<Delivery> {
        self.pump()?;
        if self.stop().is_some() {
            return Ok(Delivery::Refused(Refusal::Stopped));
        }
        if !self.check_session_before_dispatch()? {
            return Ok(Delivery::Refused(Refusal::Stopped));
        }
        if &self.observe()? != expected {
            return Ok(Delivery::Refused(Refusal::Changed));
        }
        // SAFETY: retrieve child by its fixture-local ID, never an external HWND.
        let child = unsafe { GetDlgItem(self.root, id as i32) };
        if child != self.target && child != self.decoy {
            return Ok(Delivery::Refused(Refusal::Changed));
        }
        let actual = self.control(child)?;
        if !actual.enabled
            || !actual.visible
            || !actual.button
            || actual.name != TARGET
            || !self.foreground()
            || self.stop().is_some()
        {
            return Ok(Delivery::Refused(Refusal::Changed));
        }
        // Re-drain pending fixture-thread input immediately before delivery.
        // If processing any message changes the scene or raises Stop, refuse.
        let mut pending: MSG = unsafe { std::mem::zeroed() };
        // SAFETY: non-removing check on our own thread's queue only.
        while unsafe { PeekMessageW(&mut pending, null_mut(), 0, 0, PM_NOREMOVE) } != 0 {
            self.pump()?;
            if self.stop().is_some() {
                return Ok(Delivery::Refused(Refusal::Stopped));
            }
            if &self.observe()? != expected {
                return Ok(Delivery::Refused(Refusal::Changed));
            }
        }
        if !self.foreground() || self.stop().is_some() {
            return Ok(Delivery::Refused(Refusal::Stopped));
        }
        // SAFETY: compare only against our own hidden root. A hidden
        // diagnostic must never become the foreground window.
        if !self.interactive && unsafe { GetForegroundWindow() == self.root } {
            RECEIVER.with_borrow_mut(|state| {
                if let Some(state) = state {
                    state.signal(StopReason::FocusLost, false);
                }
            });
            return Ok(Delivery::Refused(Refusal::Stopped));
        }
        RECEIVER.with_borrow_mut(|state| {
            if let Some(state) = state {
                state.active = Some(key);
            }
        });
        // The final empty-queue check and local gate are the linearization
        // point. A later queued input cannot retroactively cancel this delivery.
        let at = stamp(self.clock);
        // SAFETY: same-thread owned, semantically verified button only.
        // Its WM_COMMAND handler independently identifies the receiving HWND.
        unsafe { SendMessageW(child, BM_CLICK, 0, 0) };
        RECEIVER.with_borrow_mut(|state| {
            if let Some(state) = state {
                state.active = None;
            }
        });
        if !self.interactive && unsafe { GetForegroundWindow() == self.root } {
            RECEIVER.with_borrow_mut(|state| {
                if let Some(state) = state {
                    state.signal(StopReason::FocusLost, false);
                }
            });
        }
        Ok(Delivery::Sent(at))
    }

    fn read_visible_effect(&self) -> io::Result<Option<Effect>> {
        let witness = self.witness();
        let Some(effect) = witness.effects.last() else {
            return Ok(None);
        };
        let expected = format!(
            "Effects: {} - {:?} {}",
            effect.count, effect.role, effect.key.trial
        );
        Ok((window_text(self.effect) == expected).then_some(*effect))
    }

    fn witness(&self) -> Witness {
        RECEIVER.with_borrow(|state| {
            state
                .as_ref()
                .map(|state| state.witness.clone())
                .unwrap_or_default()
        })
    }

    fn status(&mut self, outcome: Outcome) -> io::Result<()> {
        // SAFETY: hide both fixture controls before sealing their witness.
        unsafe {
            ShowWindow(self.target, SW_HIDE);
            ShowWindow(self.decoy, SW_HIDE);
        }
        self.pump()?;
        RECEIVER.with_borrow_mut(|state| {
            if let Some(state) = state {
                state.running = false;
            }
        });
        set_text(self.status, &format!("{outcome:?}"))
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        // SAFETY: destruction is restricted to the owned fixture root (and
        // its owned children); called on its creation thread.
        unsafe {
            if self.interactive {
                WTSUnRegisterSessionNotification(self.root);
            }
            DestroyWindow(self.root);
        }
        RECEIVER.with_borrow_mut(|state| *state = None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_goal_edit_and_restore_invalidates_pending_selection() {
        let mut consent = PendingConsent::default();
        consent.select();
        let original = consent.requested.unwrap();
        assert!(consent.current(original));
        consent.edited();
        consent.edited();
        assert!(
            !consent.current(original),
            "restored goal resurrected stale selection"
        );
        consent.select();
        assert!(consent.current(consent.requested.unwrap()));
    }

    #[test]
    fn only_a_verified_active_nonzero_session_is_eligible() {
        assert!(terminal_session_eligible(1, Some(0)));
        assert!(!terminal_session_eligible(0, Some(0)));
        assert!(!terminal_session_eligible(1, Some(4)));
        assert!(!terminal_session_eligible(1, None));
    }

    #[test]
    fn nonclient_button_press_revokes_before_default_modal_processing() {
        assert!(nonclient_takeover(WM_NCLBUTTONDOWN));
        assert!(nonclient_takeover(WM_NCRBUTTONDOWN));
        assert!(nonclient_takeover(WM_NCMBUTTONDOWN));
        assert!(nonclient_takeover(WM_NCXBUTTONDOWN));
        assert!(nonclient_takeover(WM_NCLBUTTONDBLCLK));
        assert!(nonclient_takeover(WM_SYSCOMMAND));
        assert!(!nonclient_takeover(WM_NCMOUSEMOVE));
    }
}
