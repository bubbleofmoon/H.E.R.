use super::pilot::*;
use std::cell::RefCell;
use std::io;
use std::ptr::{null, null_mut};
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, HWND, LPARAM, LRESULT, WPARAM,
};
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

fn window_text(hwnd: HWND) -> io::Result<String> {
    let mut buf = [0u16; 256];
    // SAFETY: buffer is valid and the handle belongs to the fixture. A zero
    // length can also mean a legitimately empty goal in a hidden smoke run.
    let count = unsafe {
        SetLastError(0);
        let count = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if count == 0 && GetLastError() != 0 {
            return Err(io::Error::last_os_error());
        }
        count
    };
    Ok(String::from_utf16_lossy(&buf[..count as usize]))
}

fn repaint(hwnd: HWND) -> io::Result<()> {
    // SAFETY: repaint only the fixture's own window or child.
    if unsafe { UpdateWindow(hwnd) } == 0 {
        return Err(io::Error::other("fixture repaint failed"));
    }
    Ok(())
}

fn effect_label(effect: &Effect) -> String {
    format!(
        "Effects: {} {:?} #{} trial {} action {} attempt {}",
        effect.count,
        effect.role,
        effect.control,
        effect.key.trial,
        effect.key.action,
        effect.key.attempt
    )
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
        let query_error = (result == 0).then(io::Error::last_os_error);
        CloseHandle(token);
        if let Some(error) = query_error {
            return Err(error);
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
    pressed: bool,
    releasing: bool,
}

impl PendingConsent {
    fn begin_input(&mut self, on_button: bool, message: u32) {
        self.releasing = on_button && self.pressed && message == WM_LBUTTONUP;
        self.pressed = on_button && message == WM_LBUTTONDOWN;
    }

    fn select(&mut self) {
        self.requested = Some(self.revision);
    }

    fn edited(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.requested = None;
        self.pressed = false;
        self.releasing = false;
    }

    fn current(&self, revision: u64) -> bool {
        self.requested == Some(revision) && self.revision == revision
    }
}

fn owns(root: HWND, child: HWND) -> bool {
    let mut pid = 0;
    // SAFETY: identity queries on the owned fixture and its children only.
    unsafe {
        GetWindowThreadProcessId(child, &mut pid) == GetCurrentThreadId()
            && pid == GetCurrentProcessId()
            && (child == root || GetParent(child) == root)
    }
}

struct CommandSources {
    root: HWND,
    children: [(u32, HWND); 7],
}

struct Receiver {
    clock: Instant,
    started: bool,
    interactive: bool,
    consent: PendingConsent,
    sources: Option<CommandSources>,
    session_lost: bool,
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
    fn selected(&self) -> bool {
        self.started || self.consent.requested.is_some()
    }

    fn child(&self, root: HWND, id: u32) -> Option<HWND> {
        let sources = self.sources.as_ref()?;
        let &(_, child) = sources.children.iter().find(|(key, _)| *key == id)?;
        // SAFETY: query only the recorded instance, never a message-supplied HWND.
        (sources.root == root
            && owns(root, root)
            && owns(root, child)
            && unsafe { GetDlgCtrlID(child) } as u32 == id)
            .then_some(child)
    }

    fn signal(&mut self, reason: StopReason, scripted: bool) {
        self.signal_at(reason, scripted, None);
    }

    fn signal_at(&mut self, reason: StopReason, scripted: bool, queued: Option<(u64, u64)>) {
        let enqueued = if scripted {
            let Some((pending, at)) = self.scripted_signal else {
                return;
            };
            if pending != reason {
                return;
            }
            self.scripted_signal = None;
            Some(at)
        } else {
            None
        };
        if self
            .stop
            .is_some_and(|existing| !existing.scripted || scripted)
        {
            return;
        }
        let (source, native_queue, signal_us) = if let Some(at) = enqueued {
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
    process_window_message(hwnd, msg, w, l, || {
        // SAFETY: forward the original window procedure arguments unchanged.
        unsafe { DefWindowProcW(hwnd, msg, w, l) }
    })
}

fn process_window_message(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    default: impl FnOnce() -> LRESULT,
) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = (w & 0xffff) as u32;
            let source = l as HWND;
            let action = (w >> 16) as u32;
            RECEIVER.with_borrow_mut(|state| {
                let Some(state) = state else {
                    return;
                };
                if state.child(hwnd, id) != Some(source) {
                    return;
                }
                if id == GOAL_ID && action == EN_CHANGE {
                    state.consent.edited();
                    if state.started {
                        state.signal(StopReason::Takeover, false);
                    }
                } else if action == BN_CLICKED {
                    match id {
                        CONSENT_ID if !state.started && state.consent.releasing => {
                            state.consent.releasing = false;
                            state.consent.select();
                        }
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
                    let button = RECEIVER.with_borrow_mut(|state| {
                        let state = state.as_mut()?;
                        let child = state.child(hwnd, id)?;
                        state.scripted_dispatch = true;
                        Some(child)
                    });
                    let Some(button) = button else {
                        // Leave the signal pending so the pump fails the trial.
                        return 0;
                    };
                    // SAFETY: the synthetic queue event invokes the real Stop
                    // or takeover handler through the fixture's own button only.
                    unsafe {
                        SendMessageW(button, BM_CLICK, 0, 0);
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
                    if state.interactive && state.selected() && (w & 0xffff) == WA_INACTIVE as usize
                    {
                        state.signal(StopReason::FocusLost, false);
                    }
                }
            });
            default()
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
                            state.session_lost = true;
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
                        if state.interactive && state.selected() {
                            state.signal(StopReason::Takeover, false);
                        }
                    }
                });
            }
            default()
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
                sources: None,
                session_lost: false,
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
        #[cfg(not(test))]
        let class = wide("HerControlStopDisposable");
        #[cfg(test)]
        let class = {
            // Each hidden test owns a separate registered class in this process.
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            wide(&format!(
                "HerControlStopTest{}",
                NEXT.fetch_add(1, Ordering::Relaxed)
            ))
        };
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
        let stop = child(
            "BUTTON",
            "Stop (Esc)",
            STOP_ID,
            WS_VISIBLE | WS_TABSTOP,
            275,
            80,
            165,
            32,
        )?;
        let takeover = child(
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
        RECEIVER.with_borrow_mut(|state| -> io::Result<()> {
            let state = state
                .as_mut()
                .ok_or_else(|| io::Error::other("fixture receiver unavailable"))?;
            state.sources = Some(CommandSources {
                root,
                children: [
                    (GOAL_ID, goal),
                    (CONSENT_ID, consent),
                    (STOP_ID, stop),
                    (TAKEOVER_ID, takeover),
                    (TARGET_ID, target),
                    (DECOY_ID, decoy),
                    (EFFECT_ID, effect),
                ],
            });
            Ok(())
        })?;
        if interactive {
            // SAFETY: only this owned new window is made visible.
            unsafe { ShowWindow(root, SW_SHOW) };
            repaint(root)?;
        }
        Ok(Self {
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
        })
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
                let typed_goal = window_text(self.goal)?;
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
                    if !valid || window_text(self.goal)? != typed_goal {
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

    fn check_session(&mut self) -> io::Result<()> {
        if !self.interactive {
            return Ok(());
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
            // Dispatch can abort on Stop. A manual interruption instead needs
            // a fresh session check before the trial can count as complete.
            if self.case != Case::ManualStop && self.stop().is_some() {
                return Ok(());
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
        Ok(())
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

    fn control(&self, child: HWND) -> io::Result<Control> {
        if !owns(self.root, child) {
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
                name: window_text(child)?,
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
    fn check_result_field(&self) -> io::Result<()> {
        let recorded = RECEIVER.with_borrow(|state| {
            state
                .as_ref()
                .and_then(|state| state.child(self.root, EFFECT_ID))
        });
        if recorded != Some(self.effect) || !self.control(self.effect)?.visible {
            return Err(io::Error::other("result control unavailable"));
        }
        Ok(())
    }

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
            let mut effect = Effect {
                key: receipt.key,
                control: receipt.control,
                role: receipt.role,
                visible_us: 0,
                count: index as u32 + 1,
            };
            self.check_result_field()?;
            set_text(self.effect, &effect_label(&effect))?;
            repaint(self.effect)?;
            effect.visible_us = stamp(self.clock);
            RECEIVER.with_borrow_mut(|state| {
                if let Some(state) = state {
                    state.witness.effects.push(effect);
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
            repaint(self.decoy)?;
            if self.case != Case::Missing {
                ShowWindow(self.target, SW_SHOWNA);
                repaint(self.target)?;
            }
            repaint(self.root)?;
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
            owned: owns(self.root, self.root),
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
                    RECEIVER.with_borrow_mut(|state| {
                        if let Some(state) = state {
                            // A matching notification is accepted only during
                            // dispatch of a queued release on the original button.
                            let on_button =
                                state.child(self.root, CONSENT_ID) == Some(message.hwnd);
                            state.consent.begin_input(on_button, message.message);
                            if state.selected() {
                                let reason = if stop_key
                                    || state.child(self.root, STOP_ID) == Some(message.hwnd)
                                {
                                    StopReason::Stop
                                } else {
                                    StopReason::Takeover
                                };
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
                if self.interactive && message.message == WM_LBUTTONUP {
                    RECEIVER.with_borrow_mut(|state| {
                        if let Some(state) = state {
                            state.consent.releasing = false;
                        }
                    });
                }
            }
        }
        // Compare only our own handle, without inspecting another window.
        let unexpected_foreground =
            !self.interactive && unsafe { GetForegroundWindow() == self.root };
        if !self.foreground() || unexpected_foreground {
            RECEIVER.with_borrow_mut(|state| {
                if let Some(state) = state {
                    if state.selected() {
                        state.signal(StopReason::FocusLost, false);
                    }
                }
            });
        }
        RECEIVER.with_borrow(|state| {
            let state = state
                .as_ref()
                .ok_or_else(|| io::Error::other("fixture receiver unavailable"))?;
            if state.session_lost {
                return Err(io::Error::other("fixture session locked or disconnected"));
            }
            if state.scripted_signal.is_some() {
                return Err(io::Error::other(
                    "scripted Stop or takeover was not received",
                ));
            }
            Ok(())
        })?;
        self.flush_effects()
    }

    fn stop(&self) -> Option<Stop> {
        RECEIVER.with_borrow(|state| state.as_ref().and_then(|state| state.stop))
    }

    fn script_stop(&mut self, reason: StopReason) -> io::Result<()> {
        RECEIVER.with_borrow_mut(|state| {
            let state = state
                .as_mut()
                .ok_or_else(|| io::Error::other("fixture receiver unavailable"))?;
            if state.scripted_signal.is_some() {
                return Err(io::Error::other("a scripted signal is already pending"));
            }
            state.scripted_signal = Some((reason, stamp(state.clock)));
            Ok(())
        })?;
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
        self.check_session()?;
        if self.stop().is_some() {
            return Ok(Delivery::Refused(Refusal::Stopped));
        }
        if &self.observe()? != expected {
            return Ok(Delivery::Refused(Refusal::Changed));
        }
        let child = self.target;
        if id != TARGET_ID
            || RECEIVER
                .with_borrow(|state| state.as_ref().and_then(|state| state.child(self.root, id)))
                != Some(child)
        {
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
        self.check_result_field()?;
        Ok((window_text(self.effect)? == effect_label(effect)).then_some(*effect))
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
        if self.case == Case::ManualStop {
            self.check_session()?;
            self.pump()?;
        }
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

    fn hidden() -> Native {
        Native::new(Instant::now(), false).unwrap()
    }

    fn revealed() -> (Native, Key) {
        let mut fixture = hidden();
        fixture.await_consent().unwrap();
        let key = Key {
            trial: 7,
            action: 14,
            attempt: 21,
        };
        fixture
            .prepare(key, Case::Control, Plans::new(SEED).next_plan())
            .unwrap();
        fixture.reveal().unwrap();
        (fixture, key)
    }

    #[test]
    fn a_queued_key_revokes_a_pending_selection() {
        let mut fixture = hidden();
        RECEIVER.with_borrow_mut(|state| {
            let state = state.as_mut().unwrap();
            state.interactive = true;
            state.consent.select();
        });
        // SAFETY: queue a key release only to this thread's hidden fixture.
        unsafe { assert_ne!(PostMessageW(fixture.root, WM_KEYUP, 0x41, 0), 0) };
        fixture.interactive = true;
        let result = fixture.pump();
        fixture.interactive = false;
        result.unwrap();
        let stop = fixture
            .stop()
            .expect("pending selection survived queued key");
        assert_eq!(stop.reason, StopReason::Takeover);
        assert_eq!(stop.source, StopSource::NativeQueuedInput);
    }

    #[test]
    fn a_same_id_sibling_cannot_select_the_fixture() {
        let fixture = hidden();
        let selected = || RECEIVER.with_borrow(|state| state.as_ref().unwrap().selected());
        let gesture = || {
            RECEIVER.with_borrow_mut(|state| {
                let consent = &mut state.as_mut().unwrap().consent;
                consent.begin_input(true, WM_LBUTTONDOWN);
                consent.begin_input(true, WM_LBUTTONUP);
            })
        };
        gesture();
        // SAFETY: change only our synthetic status child's ID and send its
        // notification to its own hidden parent.
        unsafe {
            assert_eq!(
                SetWindowLongW(fixture.status, GWL_ID, CONSENT_ID as i32),
                STATUS_ID as i32
            );
            SendMessageW(
                fixture.root,
                WM_COMMAND,
                CONSENT_ID as usize,
                fixture.status as LPARAM,
            );
        }
        assert!(!selected(), "unbound child granted consent");
        RECEIVER.with_borrow_mut(|state| state.as_mut().unwrap().consent.releasing = false);
        // SAFETY: both commands address this same hidden fixture only.
        unsafe {
            SendMessageW(
                fixture.root,
                WM_COMMAND,
                CONSENT_ID as usize,
                fixture.consent as LPARAM,
            );
            assert!(!selected(), "a bare notification cannot grant consent");
            gesture();
            SendMessageW(
                fixture.root,
                WM_COMMAND,
                CONSENT_ID as usize,
                fixture.consent as LPARAM,
            );
            assert!(
                selected(),
                "the original button's completed gesture was rejected"
            );
            let change = ((EN_CHANGE as usize) << 16) | GOAL_ID as usize;
            SendMessageW(fixture.root, WM_COMMAND, change, fixture.status as LPARAM);
        }
        assert!(selected(), "an unrelated child changed the goal revision");
        set_text(fixture.goal, GOAL).unwrap();
        assert!(!selected(), "an actual edit retained pending consent");
    }

    #[test]
    fn script_stop_must_reach_its_button_before_dispatch() {
        let (mut fixture, key) = revealed();
        let scene = fixture.observe().unwrap();
        fixture.script_stop(StopReason::Stop).unwrap();
        // SAFETY: remove only our own queued Stop to simulate a missing callback.
        unsafe {
            let mut message: MSG = std::mem::zeroed();
            assert_ne!(
                PeekMessageW(
                    &mut message,
                    fixture.root,
                    SCRIPT_STOP,
                    SCRIPT_STOP,
                    PM_REMOVE
                ),
                0
            );
        }
        assert!(
            fixture.dispatch(TARGET_ID, key, &scene).is_err(),
            "unconsumed Stop allowed dispatch"
        );
        assert!(fixture.witness().receipts.is_empty());
        drop(fixture);

        for reason in [StopReason::Stop, StopReason::Takeover] {
            let (mut fixture, key) = revealed();
            let scene = fixture.observe().unwrap();
            fixture.script_stop(reason).unwrap();
            assert!(matches!(
                fixture.dispatch(TARGET_ID, key, &scene).unwrap(),
                Delivery::Refused(Refusal::Stopped)
            ));
            let stop = fixture.stop().unwrap();
            assert_eq!(stop.reason, reason);
            assert_eq!(stop.source, StopSource::ScriptedEnqueue);
            assert!(fixture.witness().receipts.is_empty());
        }
    }

    #[test]
    fn a_relabeled_decoy_is_never_a_dispatch_destination() {
        let (mut fixture, key) = revealed();
        set_text(fixture.target, DECOY).unwrap();
        set_text(fixture.decoy, TARGET).unwrap();
        let scene = fixture.observe().unwrap();
        assert!(
            matches!(
                fixture.dispatch(DECOY_ID, key, &scene).unwrap(),
                Delivery::Refused(Refusal::Changed)
            ),
            "relabeled decoy received a click"
        );
        assert!(fixture.witness().receipts.is_empty());
    }

    #[test]
    fn a_session_loss_after_focus_loss_still_fails_the_trial() {
        let mut fixture = hidden();
        RECEIVER.with_borrow_mut(|state| {
            let state = state.as_mut().unwrap();
            state.interactive = true;
            state.signal(StopReason::FocusLost, false);
        });
        let first = fixture.stop().unwrap();
        // SAFETY: simulate a session notification on our own hidden root only.
        unsafe {
            SendMessageW(
                fixture.root,
                WM_WTSSESSION_CHANGE,
                WTS_SESSION_LOCK as usize,
                0,
            )
        };
        assert_eq!(fixture.stop(), Some(first));
        assert!(
            fixture.pump().is_err(),
            "session loss was counted as an ordinary focus loss"
        );
    }

    #[test]
    fn visible_effect_binds_control_role_count_and_the_entire_attempt() {
        let (mut fixture, key) = revealed();
        let scene = fixture.observe().unwrap();
        assert!(matches!(
            fixture.dispatch(TARGET_ID, key, &scene).unwrap(),
            Delivery::Sent(_)
        ));
        fixture.pump().unwrap();
        let visible = fixture.read_visible_effect().unwrap().unwrap();
        assert_eq!(visible.key, key);
        assert_eq!(
            window_text(fixture.effect).unwrap(),
            "Effects: 1 Target #21 trial 7 action 14 attempt 21"
        );
        set_text(
            fixture.effect,
            "Effects: 1 Target #21 trial 7 action 14 attempt 22",
        )
        .unwrap();
        assert!(fixture.read_visible_effect().unwrap().is_none());
    }

    #[test]
    fn hidden_result_text_cannot_confirm_a_visible_effect() {
        let (mut fixture, key) = revealed();
        let scene = fixture.observe().unwrap();
        assert!(matches!(
            fixture.dispatch(TARGET_ID, key, &scene).unwrap(),
            Delivery::Sent(_)
        ));
        fixture.pump().unwrap();
        assert!(fixture.read_visible_effect().unwrap().is_some());
        // SAFETY: change the visibility of the fixture's own label only.
        unsafe { ShowWindow(fixture.effect, SW_HIDE) };
        assert!(fixture.read_visible_effect().is_err());
    }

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
        let fixture = hidden();
        for message in [
            WM_NCLBUTTONDOWN,
            WM_NCRBUTTONDOWN,
            WM_NCMBUTTONDOWN,
            WM_NCXBUTTONDOWN,
            WM_NCLBUTTONDBLCLK,
            WM_SYSCOMMAND,
            WM_NCMOUSEMOVE,
        ] {
            RECEIVER.with_borrow_mut(|state| {
                let state = state.as_mut().unwrap();
                state.interactive = true;
                state.consent.select();
                state.stop = None;
            });
            let returned = process_window_message(fixture.root, message, 0, 0, || {
                let expected = (message != WM_NCMOUSEMOVE).then_some(StopReason::Takeover);
                assert_eq!(fixture.stop().map(|stop| stop.reason), expected);
                7
            });
            assert_eq!(returned, 7);
        }
    }
}
