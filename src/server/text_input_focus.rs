//! Whether the host's keyboard focus is in a field that takes text, for a phone or tablet
//! viewer that opens its soft keyboard then. The viewer asks for it with
//! `OptionMessage.follow_text_input_focus` (its option, off by default); a session that did
//! not ask costs nothing here.

use std::time::{Duration, Instant};

/// How often a following session looks at the focus.
pub(super) const SAMPLE_INTERVAL: Duration = Duration::from_millis(300);
/// After a click of the session, the state is sent once even when it did not change: the
/// user may have closed the keyboard and clicked the same field again. The delay lets the
/// click move the focus first.
const AFTER_CLICK: Duration = Duration::from_millis(250);

/// `Some(true)`: a text field has the focus; `Some(false)`: something else has it, or
/// nothing; `None`: this host cannot tell.
pub(super) fn probe() -> Option<bool> {
    platform::probe()
}

#[cfg(windows)]
mod platform {
    use std::{mem, ptr};
    use winapi::{
        shared::minwindef::{DWORD, FALSE},
        um::winuser::{
            GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId, GUITHREADINFO,
        },
    };

    pub(super) fn probe() -> Option<bool> {
        let foreground = unsafe {
            // SAFETY: no arguments; a null result means no foreground window.
            GetForegroundWindow()
        };
        if foreground.is_null() {
            return Some(false);
        }
        let thread = unsafe {
            // SAFETY: `foreground` is a window handle; the process id output is optional.
            GetWindowThreadProcessId(foreground, ptr::null_mut())
        };
        if thread == 0 {
            return Some(false);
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
        if got == FALSE {
            return None;
        }
        // A text caret: the focus is in a field that takes text. Classic edit controls and
        // most programs that edit text create one. A program that draws its own caret
        // without the system's is not seen here.
        Some(!info.hwndCaret.is_null())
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
}

#[cfg(not(any(windows, target_os = "android")))]
mod platform {
    pub(super) fn probe() -> Option<bool> {
        None
    }
}

/// What a following session has been told, and when it must hear again after a click.
#[derive(Debug, Default)]
pub(super) struct TextInputFocusFollower {
    sent: Option<bool>,
    report_at: Option<Instant>,
}

impl TextInputFocusFollower {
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
}
