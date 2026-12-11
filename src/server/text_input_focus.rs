//! Whether the host's keyboard focus is in a field that takes text, for a phone or tablet
//! viewer that opens its soft keyboard then. The viewer asks for it with
//! `OptionMessage.follow_text_input_focus` (its option, off by default); a session that did
//! not ask costs nothing here.

use std::time::{Duration, Instant};

/// How often a following session looks at the focus.
pub(super) const SAMPLE_INTERVAL: Duration = Duration::from_millis(300);
/// After a click of the session, the state is sent once even when it did not change: the
/// user may have closed the keyboard and clicked the same field again. The delay lets the
/// click move the focus first, and the Windows watcher look at it.
const AFTER_CLICK: Duration = Duration::from_millis(400);

/// `Some(true)`: a text field has the focus; `Some(false)`: something else has it, or
/// nothing; `None`: this host cannot tell.
pub(super) fn probe() -> Option<bool> {
    platform::probe()
}

/// The kind of the focused element, as UI Automation reports it.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq)]
enum ElementKind {
    Edit,
    Document,
    Other,
}

/// Whether the focused element takes text, from what UI Automation reports. Seen on
/// Windows 11 (2026-12-11):
/// - an edit field (the Run dialog, Edge's address bar): `Edit`, value not read-only;
/// - Notepad's text: a `Document` whose value is not read-only;
/// - Windows Terminal: class `TermControl` (a `Text` element without a value);
/// - a web page without a field: a read-only `Document`;
/// - a file in Explorer: a list item whose value can change (renaming): not text input.
#[cfg(any(windows, test))]
fn takes_text(class: &str, kind: ElementKind, value_read_only: Option<bool>) -> bool {
    if class == "TermControl" {
        return true;
    }
    match (kind, value_read_only) {
        (ElementKind::Edit | ElementKind::Document, Some(read_only)) => !read_only,
        // An edit field without a value still takes text; a document without one is
        // content to read.
        (ElementKind::Edit, None) => true,
        _ => false,
    }
}

#[cfg(windows)]
mod platform {
    use super::{takes_text, ElementKind};
    use hbb_common::log;
    use std::{
        mem, ptr,
        sync::{
            atomic::{AtomicU8, Ordering},
            Condvar, Mutex, Once,
        },
        time::Duration,
    };
    use winapi::{
        shared::minwindef::{DWORD, FALSE},
        um::winuser::{
            GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
            GUITHREADINFO,
        },
    };
    use windows::Win32::{
        System::Com::{
            CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
        },
        UI::Accessibility::{
            CUIAutomation, IUIAutomation, IUIAutomationValuePattern, UIA_DocumentControlTypeId,
            UIA_EditControlTypeId, UIA_ValuePatternId,
        },
    };

    const UNKNOWN: u8 = 0;
    const NOT_TEXT: u8 = 1;
    const TEXT: u8 = 2;
    /// How often the watcher looks while a session follows the focus.
    const WATCH_INTERVAL: Duration = Duration::from_millis(200);

    static STATE: AtomicU8 = AtomicU8::new(UNKNOWN);
    static FOLLOWERS: Mutex<usize> = Mutex::new(0);
    static WAKE: Condvar = Condvar::new();
    static START: Once = Once::new();

    /// While one is alive, the watcher thread looks at the focus. UI Automation asks the
    /// focused program across processes and can wait on a program that hangs; the watcher
    /// does that on its own thread, and the sessions read what it found last.
    #[derive(Debug)]
    pub(super) struct Watch(());

    impl Watch {
        pub(super) fn start() -> Self {
            *FOLLOWERS.lock().unwrap() += 1;
            START.call_once(|| {
                if let Err(err) = std::thread::Builder::new()
                    .name("text-input-focus".to_owned())
                    .spawn(watch)
                {
                    log::warn!("text input focus: no watcher thread: {err}");
                }
            });
            WAKE.notify_all();
            Watch(())
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            let mut followers = FOLLOWERS.lock().unwrap();
            *followers = followers.saturating_sub(1);
            if *followers == 0 {
                STATE.store(UNKNOWN, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn probe() -> Option<bool> {
        match STATE.load(Ordering::Relaxed) {
            TEXT => Some(true),
            NOT_TEXT => Some(false),
            _ => None,
        }
    }

    fn watch() {
        let automation: Option<IUIAutomation> = unsafe {
            // SAFETY: COM is initialized once for this thread, which keeps it until the
            // process ends; the UI Automation object is used on this thread only.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
        }
        .map_err(|err| log::warn!("text input focus: UI Automation unavailable: {err}"))
        .ok();
        loop {
            {
                let mut followers = FOLLOWERS.lock().unwrap();
                while *followers == 0 {
                    followers = WAKE.wait(followers).unwrap();
                }
            }
            let text =
                foreground_takes_text() || automation.as_ref().is_some_and(focused_takes_text);
            if *FOLLOWERS.lock().unwrap() > 0 {
                STATE.store(if text { TEXT } else { NOT_TEXT }, Ordering::Relaxed);
            }
            std::thread::sleep(WATCH_INTERVAL);
        }
    }

    /// The foreground window: a console window, or a thread with a text caret (classic edit
    /// controls, Notepad, most programs that edit text).
    fn foreground_takes_text() -> bool {
        let foreground = unsafe {
            // SAFETY: no arguments; a null result means no foreground window.
            GetForegroundWindow()
        };
        if foreground.is_null() {
            return false;
        }
        let mut class = [0u16; 64];
        let len = unsafe {
            // SAFETY: `foreground` is a window handle and `class` is writable for its length.
            GetClassNameW(foreground, class.as_mut_ptr(), class.len() as i32)
        };
        if len > 0 && String::from_utf16_lossy(&class[..len as usize]) == "ConsoleWindowClass" {
            return true;
        }
        let thread = unsafe {
            // SAFETY: `foreground` is a window handle; the process id output is optional.
            GetWindowThreadProcessId(foreground, ptr::null_mut())
        };
        if thread == 0 {
            return false;
        }
        let mut info: GUITHREADINFO = unsafe {
            // SAFETY: a plain Win32 output structure, zeroed before its size is set.
            mem::zeroed()
        };
        info.cbSize = mem::size_of::<GUITHREADINFO>() as DWORD;
        let got = unsafe {
            // SAFETY: `thread` is nonzero and `info` is writable storage of the documented type.
            GetGUIThreadInfo(thread, &mut info)
        };
        got != FALSE && !info.hwndCaret.is_null()
    }

    /// The UI Automation focused element: Windows Terminal, edit fields of modern programs
    /// and browsers, which draw their caret without the system's.
    fn focused_takes_text(automation: &IUIAutomation) -> bool {
        unsafe {
            // SAFETY: COM calls on the thread that created `automation`; every result is
            // checked, and the interfaces are released when dropped.
            let Ok(element) = automation.GetFocusedElement() else {
                return false;
            };
            let class = element
                .CurrentClassName()
                .map(|name| name.to_string())
                .unwrap_or_default();
            let kind = match element.CurrentControlType() {
                Ok(kind) if kind == UIA_EditControlTypeId => ElementKind::Edit,
                Ok(kind) if kind == UIA_DocumentControlTypeId => ElementKind::Document,
                _ => ElementKind::Other,
            };
            let value_read_only = if kind == ElementKind::Other {
                None
            } else {
                element
                    .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                    .and_then(|value| value.CurrentIsReadOnly())
                    .ok()
                    .map(|read_only| read_only.as_bool())
            };
            takes_text(&class, kind, value_read_only)
        }
    }
}

#[cfg(target_os = "android")]
mod platform {
    pub(super) fn probe() -> Option<bool> {
        // The accessibility service answers: "1" an editable field has the input focus, "0"
        // not, "" when the service is not running.
        match scrap::android::call_main_service_get_by_name("text_input_focus")
            .ok()?
            .as_str()
        {
            "1" => Some(true),
            "0" => Some(false),
            _ => None,
        }
    }

    #[derive(Debug)]
    pub(super) struct Watch(());

    impl Watch {
        pub(super) fn start() -> Self {
            Watch(())
        }
    }
}

#[cfg(not(any(windows, target_os = "android")))]
mod platform {
    pub(super) fn probe() -> Option<bool> {
        None
    }

    #[derive(Debug)]
    pub(super) struct Watch(());

    impl Watch {
        pub(super) fn start() -> Self {
            Watch(())
        }
    }
}

/// What a following session has been told, and when it must hear again after a click.
#[derive(Debug, Default)]
pub(super) struct TextInputFocusFollower {
    sent: Option<bool>,
    report_at: Option<Instant>,
    // Keeps the host looking at the focus while the session follows it.
    _watch: Option<platform::Watch>,
}

impl TextInputFocusFollower {
    /// A session that has asked to follow the focus.
    pub(super) fn following() -> Self {
        Self {
            _watch: Some(platform::Watch::start()),
            ..Default::default()
        }
    }

    /// A click of the session: send the state once more after it has moved the focus.
    pub(super) fn clicked(&mut self, now: Instant) {
        self.report_at = Some(now + AFTER_CLICK);
    }

    /// The state to send now, if any: a change, or the state after a click. An unknown
    /// state sends nothing.
    pub(super) fn next(&mut self, state: Option<bool>, now: Instant) -> Option<bool> {
        let after_click = self.report_at.is_some_and(|at| now >= at);
        if after_click {
            self.report_at = None;
        }
        let state = state?;
        if self.sent == Some(state) && !after_click {
            return None;
        }
        self.sent = Some(state);
        Some(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_is_sent_once() {
        let now = Instant::now();
        let mut follower = TextInputFocusFollower::default();
        assert_eq!(follower.next(Some(false), now), Some(false));
        assert_eq!(follower.next(Some(false), now), None);
        assert_eq!(follower.next(Some(true), now), Some(true));
        assert_eq!(follower.next(Some(true), now), None);
        // A host that cannot tell sends nothing, and the last state stands.
        assert_eq!(follower.next(None, now), None);
        assert_eq!(follower.next(Some(true), now), None);
    }

    #[test]
    fn a_click_sends_the_state_again_once_it_has_moved_the_focus() {
        let now = Instant::now();
        let mut follower = TextInputFocusFollower::default();
        assert_eq!(follower.next(Some(true), now), Some(true));
        follower.clicked(now);
        // Not before the click had its time to move the focus.
        assert_eq!(
            follower.next(Some(true), now + Duration::from_millis(100)),
            None
        );
        let later = now + AFTER_CLICK;
        assert_eq!(follower.next(Some(true), later), Some(true));
        assert_eq!(follower.next(Some(true), later), None);
        // A click that moved the focus away is a change anyway.
        follower.clicked(later);
        assert_eq!(follower.next(Some(false), later + AFTER_CLICK), Some(false));
    }

    #[test]
    fn what_takes_text_as_windows_11_reports_it() {
        use ElementKind::*;
        // The Run dialog, Edge's address bar, a field of a web page.
        assert!(takes_text("Edit", Edit, Some(false)));
        assert!(takes_text("OmniboxViewViews", Edit, Some(false)));
        assert!(takes_text("", Edit, None));
        // Notepad.
        assert!(takes_text("RichEditD2DPT", Document, Some(false)));
        // Windows Terminal.
        assert!(takes_text("TermControl", Other, None));
        // A web page without a field, a read-only field, a document without a value.
        assert!(!takes_text("", Document, Some(true)));
        assert!(!takes_text("Edit", Edit, Some(true)));
        assert!(!takes_text("", Document, None));
        // A file in Explorer (renaming gives it a value), a link, a button, the taskbar.
        assert!(!takes_text("UIItem", Other, Some(false)));
        assert!(!takes_text("Hyperlink", Other, None));
        assert!(!takes_text("MdTextButton", Other, None));
        assert!(!takes_text("Shell_TrayWnd", Other, None));
    }

    /// On a Windows desktop, prints what the watcher sees while you click into programs:
    /// `<tests> --ignored --nocapture --exact server::text_input_focus::tests::text_input_focus_live`
    /// (`TEXT_INPUT_FOCUS_LIVE_SECS`, 30 by default).
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn text_input_focus_live() {
        let follower = TextInputFocusFollower::following();
        let secs = std::env::var("TEXT_INPUT_FOCUS_LIVE_SECS")
            .ok()
            .and_then(|secs| secs.parse().ok())
            .unwrap_or(30);
        let end = Instant::now() + Duration::from_secs(secs);
        let mut last = None;
        while Instant::now() < end {
            let state = probe();
            if state != last {
                let unix_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|since| since.as_millis())
                    .unwrap_or_default();
                println!("{unix_ms} text_input_focus={state:?}");
                last = state;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(follower);
    }

    #[test]
    fn a_following_session_starts_the_watch_and_a_plain_one_does_not() {
        assert!(TextInputFocusFollower::default()._watch.is_none());
        let follower = TextInputFocusFollower::following();
        assert!(follower._watch.is_some());
        drop(follower);
    }
}
