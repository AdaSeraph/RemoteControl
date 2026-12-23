//! Native input host support for Windows Raw Input (`WM_INPUT`), sub-pixel
//! sensitivity accumulation, adaptive micro-coalescing, and deterministic
//! cursor-lock emergency recovery.

use hbb_common::{log, SessionID};
use std::{
    ffi::CStr,
    os::raw::c_char,
    str::FromStr,
    sync::{Condvar, Mutex, Once},
    time::{Duration, Instant},
};

pub const MIN_SENSITIVITY: f64 = 0.2;
pub const MAX_SENSITIVITY: f64 = 3.0;
pub const MAX_RELATIVE_MOUSE_DELTA: i32 = 10_000;
const MICRO_COALESCE_INTERVAL: Duration = Duration::from_millis(2);

#[inline]
pub fn clamp_sensitivity(sensitivity: f64) -> f64 {
    if !sensitivity.is_finite() {
        return 1.0;
    }
    sensitivity.clamp(MIN_SENSITIVITY, MAX_SENSITIVITY)
}

#[derive(Debug)]
struct RawRelativeState {
    active_session: Option<SessionID>,
    sensitivity: f64,
    frac_x: f64,
    frac_y: f64,
    pending_dx: i32,
    pending_dy: i32,
    last_flush: Instant,
    pending_since: Option<Instant>,
}

impl Default for RawRelativeState {
    fn default() -> Self {
        Self {
            active_session: None,
            sensitivity: 1.0,
            frac_x: 0.0,
            frac_y: 0.0,
            pending_dx: 0,
            pending_dy: 0,
            last_flush: Instant::now() - MICRO_COALESCE_INTERVAL,
            pending_since: None,
        }
    }
}

impl RawRelativeState {
    fn drain_deltas(&mut self) {
        self.frac_x = 0.0;
        self.frac_y = 0.0;
        self.pending_dx = 0;
        self.pending_dy = 0;
        self.pending_since = None;
    }

    fn set_session(&mut self, session_id: Option<SessionID>, active: bool, sensitivity: f64) {
        if !active {
            if let (Some(req_sid), Some(cur_sid)) = (session_id, self.active_session) {
                if req_sid != cur_sid {
                    return;
                }
            }
            self.sensitivity = clamp_sensitivity(sensitivity);
            self.active_session = None;
            self.drain_deltas();
            return;
        }
        let clamped = clamp_sensitivity(sensitivity);
        self.sensitivity = clamped;
        if self.active_session != session_id {
            self.drain_deltas();
            self.active_session = session_id;
            self.last_flush = Instant::now() - MICRO_COALESCE_INTERVAL;
        }
    }

    fn push_raw_delta(
        &mut self,
        session_id: SessionID,
        raw_dx: i32,
        raw_dy: i32,
        now: Instant,
    ) -> Option<(SessionID, i32, i32)> {
        if self.active_session != Some(session_id) {
            return None;
        }
        if raw_dx == 0 && raw_dy == 0 {
            return None;
        }

        self.frac_x += (raw_dx as f64) * self.sensitivity;
        self.frac_y += (raw_dy as f64) * self.sensitivity;

        let ix = self.frac_x.trunc() as i32;
        let iy = self.frac_y.trunc() as i32;
        self.frac_x -= ix as f64;
        self.frac_y -= iy as f64;

        self.pending_dx = self.pending_dx.saturating_add(ix);
        self.pending_dy = self.pending_dy.saturating_add(iy);

        if self.pending_dx == 0 && self.pending_dy == 0 {
            return None;
        }

        if now.saturating_duration_since(self.last_flush) >= MICRO_COALESCE_INTERVAL {
            return self.take_clamped_batch(now);
        }

        if self.pending_since.is_none() {
            self.pending_since = Some(now);
        }
        None
    }

    fn take_clamped_batch(&mut self, now: Instant) -> Option<(SessionID, i32, i32)> {
        let sid = self.active_session?;
        if self.pending_dx == 0 && self.pending_dy == 0 {
            self.pending_since = None;
            return None;
        }
        let send_dx = self
            .pending_dx
            .clamp(-MAX_RELATIVE_MOUSE_DELTA, MAX_RELATIVE_MOUSE_DELTA);
        let send_dy = self
            .pending_dy
            .clamp(-MAX_RELATIVE_MOUSE_DELTA, MAX_RELATIVE_MOUSE_DELTA);
        self.pending_dx -= send_dx;
        self.pending_dy -= send_dy;
        self.last_flush = now;
        self.pending_since = if self.pending_dx != 0 || self.pending_dy != 0 {
            Some(now)
        } else {
            None
        };
        Some((sid, send_dx, send_dy))
    }
}

lazy_static::lazy_static! {
    static ref RAW_RELATIVE_STATE: (Mutex<RawRelativeState>, Condvar) =
        (Mutex::new(RawRelativeState::default()), Condvar::new());
}

static WORKER_ONCE: Once = Once::new();
static SAFETY_HOOKS_ONCE: Once = Once::new();

fn ensure_coalesce_worker() {
    WORKER_ONCE.call_once(|| {
        if let Err(err) = std::thread::Builder::new()
            .name("remoto-raw-mouse-coalesce".to_owned())
            .spawn(|| {
                let (lock, cvar) = &*RAW_RELATIVE_STATE;
                let mut guard = lock.lock().unwrap();
                loop {
                    while guard.active_session.is_none()
                        || (guard.pending_dx == 0 && guard.pending_dy == 0)
                    {
                        guard = cvar.wait(guard).unwrap();
                    }

                    let now = Instant::now();
                    let elapsed = now.saturating_duration_since(guard.last_flush);
                    if elapsed < MICRO_COALESCE_INTERVAL {
                        let wait_dur = MICRO_COALESCE_INTERVAL - elapsed;
                        let (new_guard, _) = cvar.wait_timeout(guard, wait_dur).unwrap();
                        guard = new_guard;
                        continue;
                    }

                    if let Some((sid, dx, dy)) = guard.take_clamped_batch(now) {
                        drop(guard);
                        dispatch_relative_delta(sid, dx, dy);
                        guard = lock.lock().unwrap();
                    }
                }
            })
        {
            log::error!("Failed to spawn raw mouse coalesce worker: {err}");
        }
    });
}

fn dispatch_relative_delta(session_id: SessionID, dx: i32, dy: i32) {
    if dx == 0 && dy == 0 {
        return;
    }
    #[cfg(feature = "flutter")]
    {
        let Some(session) = crate::flutter::sessions::get_session_by_session_id(&session_id)
        else {
            emergency_release_cursor_lock();
            return;
        };
        let kb_enabled = *session.server_keyboard_enabled.read().unwrap();
        let view_only = session.lc.read().unwrap().view_only.v;
        if !kb_enabled || view_only {
            log::warn!(
                "Revoking cursor lock / raw relative mouse due to permission change (kb_enabled={}, view_only={})",
                kb_enabled,
                view_only
            );
            emergency_release_cursor_lock();
            return;
        }
        session.send_mouse(
            crate::input::MOUSE_TYPE_MOVE_RELATIVE,
            dx,
            dy,
            false,
            false,
            false,
            false,
        );
    }
    #[cfg(not(feature = "flutter"))]
    {
        let _ = (session_id, dx, dy);
    }
}

fn parse_session_id(session_id_utf8: *const c_char) -> Option<SessionID> {
    if session_id_utf8.is_null() {
        return None;
    }
    let cstr = unsafe { CStr::from_ptr(session_id_utf8) };
    let s = cstr.to_str().ok()?.trim();
    if s.is_empty() {
        return None;
    }
    SessionID::from_str(s).ok()
}

pub fn set_raw_relative_session(session_id: Option<SessionID>, active: bool, sensitivity: f64) {
    if active {
        ensure_coalesce_worker();
    }
    let (lock, cvar) = &*RAW_RELATIVE_STATE;
    let mut state = lock.lock().unwrap();
    state.set_session(session_id, active && session_id.is_some(), sensitivity);
    cvar.notify_all();
}

pub fn push_raw_relative_delta(session_id: SessionID, raw_dx: i32, raw_dy: i32) {
    ensure_coalesce_worker();
    let batch = {
        let (lock, cvar) = &*RAW_RELATIVE_STATE;
        let mut state = lock.lock().unwrap();
        let res = state.push_raw_delta(session_id, raw_dx, raw_dy, Instant::now());
        if state.pending_dx != 0 || state.pending_dy != 0 {
            cvar.notify_all();
        }
        res
    };
    if let Some((sid, dx, dy)) = batch {
        dispatch_relative_delta(sid, dx, dy);
    }
}

pub fn set_cursor_lock_state(
    session_id: Option<SessionID>,
    configured: bool,
    suspended: bool,
    relative_active: bool,
) {
    let applied = crate::keyboard::set_cursor_lock_state(
        session_id,
        configured,
        suspended,
        relative_active,
    );
    if !applied {
        return;
    }
    if !configured || suspended || !relative_active {
        let (lock, cvar) = &*RAW_RELATIVE_STATE;
        if let Ok(mut state) = lock.lock() {
            if session_id.is_none()
                || state.active_session.is_none()
                || state.active_session == session_id
            {
                let sensitivity = state.sensitivity;
                state.set_session(session_id, false, sensitivity);
                cvar.notify_all();
            }
        }
    }
}

/// Lock-free, allocation-free Win32 cursor clip release safe for panic/exception/ctrl handlers.
#[inline]
pub fn emergency_release_cursor_lock_raw() {
    #[cfg(windows)]
    unsafe {
        winapi::um::winuser::ClipCursor(std::ptr::null());
    }
}

pub fn emergency_release_cursor_lock() {
    emergency_release_cursor_lock_raw();
    {
        let (lock, cvar) = &*RAW_RELATIVE_STATE;
        if let Ok(mut state) = lock.try_lock() {
            let sensitivity = state.sensitivity;
            state.set_session(None, false, sensitivity);
            cvar.notify_all();
        }
    }
    crate::keyboard::mark_cursor_lock_emergency_released();
}

pub fn on_session_closed(session_id: SessionID) {
    let mut should_release = crate::keyboard::cursor_lock_session_id() == Some(session_id);
    {
        let (lock, cvar) = &*RAW_RELATIVE_STATE;
        if let Ok(mut state) = lock.lock() {
            if state.active_session == Some(session_id) {
                let sensitivity = state.sensitivity;
                state.set_session(Some(session_id), false, sensitivity);
                cvar.notify_all();
                should_release = true;
            }
        }
    }
    if should_release {
        emergency_release_cursor_lock_raw();
        crate::keyboard::set_cursor_lock_state(Some(session_id), false, false, false);
    }
}

#[cfg(windows)]
mod win_hooks {
    use std::sync::atomic::{AtomicIsize, Ordering};
    use winapi::shared::minwindef::{BOOL, DWORD, FALSE};
    use winapi::um::consoleapi::SetConsoleCtrlHandler;
    use winapi::um::errhandlingapi::{
        SetUnhandledExceptionFilter, LPTOP_LEVEL_EXCEPTION_FILTER,
    };
    use winapi::um::winnt::EXCEPTION_POINTERS;

    static PREV_EXCEPTION_FILTER: AtomicIsize = AtomicIsize::new(0);

    unsafe extern "system" fn unhandled_exception_filter(
        exception_info: *mut EXCEPTION_POINTERS,
    ) -> i32 {
        super::emergency_release_cursor_lock_raw();
        let prev = PREV_EXCEPTION_FILTER.load(Ordering::Acquire);
        if prev != 0 {
            let prev_fn: LPTOP_LEVEL_EXCEPTION_FILTER = Some(std::mem::transmute(prev));
            if let Some(f) = prev_fn {
                return f(exception_info);
            }
        }
        0 // EXCEPTION_CONTINUE_SEARCH
    }

    unsafe extern "system" fn console_ctrl_handler(_ctrl_type: DWORD) -> BOOL {
        super::emergency_release_cursor_lock_raw();
        FALSE
    }

    pub fn install() {
        unsafe {
            let prev = SetUnhandledExceptionFilter(Some(unhandled_exception_filter));
            if let Some(f) = prev {
                let prev_addr = f as usize as isize;
                let self_addr = unhandled_exception_filter as *const () as usize as isize;
                if prev_addr != self_addr {
                    PREV_EXCEPTION_FILTER.store(prev_addr, Ordering::Release);
                }
            }
            SetConsoleCtrlHandler(Some(console_ctrl_handler), 1);
        }
    }
}

/// Install panic, unhandled-exception, and console-ctrl cursor recovery hooks (idempotent).
pub fn install_cursor_safety_hooks() {
    SAFETY_HOOKS_ONCE.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            emergency_release_cursor_lock_raw();
            prev_hook(info);
        }));
        #[cfg(windows)]
        win_hooks::install();
    });
}

#[no_mangle]
pub extern "C" fn remoto_set_raw_relative_session(
    session_id_utf8: *const c_char,
    active: bool,
    sensitivity_milli: i32,
) {
    let sid = parse_session_id(session_id_utf8);
    let sensitivity = (sensitivity_milli as f64) / 1000.0;
    set_raw_relative_session(sid, active && sid.is_some(), sensitivity);
}

#[no_mangle]
pub extern "C" fn remoto_push_raw_relative_delta(
    session_id_utf8: *const c_char,
    raw_dx: i32,
    raw_dy: i32,
) {
    let Some(sid) = parse_session_id(session_id_utf8) else {
        return;
    };
    push_raw_relative_delta(sid, raw_dx, raw_dy);
}

#[no_mangle]
pub extern "C" fn remoto_set_cursor_lock_state(
    session_id_utf8: *const c_char,
    configured: bool,
    suspended: bool,
    relative_active: bool,
) {
    let sid = parse_session_id(session_id_utf8);
    set_cursor_lock_state(sid, configured, suspended, relative_active);
}

#[no_mangle]
pub extern "C" fn remoto_emergency_release_cursor_lock() {
    emergency_release_cursor_lock();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    static C_ABI_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn sensitivity_clamping_bounds_and_non_finite() {
        assert_eq!(clamp_sensitivity(0.05), MIN_SENSITIVITY);
        assert_eq!(clamp_sensitivity(-2.0), MIN_SENSITIVITY);
        assert_eq!(clamp_sensitivity(1.5), 1.5);
        assert_eq!(clamp_sensitivity(5.0), MAX_SENSITIVITY);
        assert_eq!(clamp_sensitivity(f64::NAN), 1.0);
        assert_eq!(clamp_sensitivity(f64::INFINITY), 1.0);
    }

    #[test]
    fn fractional_accumulation_preserves_subpixel_deltas() {
        let sid = SessionID::new_v4();
        let mut st = RawRelativeState::default();
        st.set_session(Some(sid), true, 0.25);

        let t0 = Instant::now();
        // 3 * 0.25 = 0.75 -> < 1px, nothing emitted yet
        assert!(st.push_raw_delta(sid, 3, 0, t0).is_none());
        // +2 * 0.25 = 1.25 -> emits 1px immediately, retains 0.25
        let res = st
            .push_raw_delta(sid, 2, -4, t0 + Duration::from_millis(5))
            .expect("should emit 1, -1");
        assert_eq!(res, (sid, 1, -1));
        assert!((st.frac_x - 0.25).abs() < 1e-9);
        assert!((st.frac_y - 0.0).abs() < 1e-9);

        // Next 3 * 0.25 = 0.75 + 0.25 = 1.0 -> emits 1px
        let res2 = st
            .push_raw_delta(sid, 3, 0, t0 + Duration::from_millis(10))
            .expect("should emit 1, 0");
        assert_eq!(res2, (sid, 1, 0));
    }

    #[test]
    fn micro_coalescing_batches_within_2ms_and_clamps_to_max_delta() {
        let sid = SessionID::new_v4();
        let mut st = RawRelativeState::default();
        st.set_session(Some(sid), true, 3.0);

        let t0 = st.last_flush + Duration::from_millis(10);
        // First event flushes immediately (>= 2ms elapsed)
        let first = st.push_raw_delta(sid, 1, 1, t0).unwrap();
        assert_eq!(first, (sid, 3, 3));

        // Events within < 2ms accumulate into pending_dx/dy
        assert!(st
            .push_raw_delta(sid, 5000, -5000, t0 + Duration::from_millis(1))
            .is_none());
        assert_eq!(st.pending_dx, 15000);
        assert_eq!(st.pending_dy, -15000);

        // Flush at >= 2ms clamps to [-10000, 10000] and retains remainder
        let batch1 = st
            .take_clamped_batch(t0 + Duration::from_millis(3))
            .unwrap();
        assert_eq!(batch1, (sid, 10_000, -10_000));
        assert_eq!(st.pending_dx, 5000);
        assert_eq!(st.pending_dy, -5000);

        let batch2 = st
            .take_clamped_batch(t0 + Duration::from_millis(6))
            .unwrap();
        assert_eq!(batch2, (sid, 5000, -5000));
        assert_eq!(st.pending_dx, 0);
        assert_eq!(st.pending_dy, 0);
    }

    #[test]
    fn session_switch_and_deactivation_drain_pending_and_fractional_deltas() {
        let sid_a = SessionID::new_v4();
        let sid_b = SessionID::new_v4();
        let mut st = RawRelativeState::default();
        st.set_session(Some(sid_a), true, 0.5);

        let t0 = st.last_flush + Duration::from_millis(10);
        assert_eq!(st.push_raw_delta(sid_a, 3, 1, t0), Some((sid_a, 1, 0)));
        // Now frac_x == 0.5, frac_y == 0.5; add a sub-2ms delta
        assert!(st
            .push_raw_delta(sid_a, 2, 2, t0 + Duration::from_millis(1))
            .is_none());
        assert_eq!(st.pending_dx, 1);
        assert_eq!(st.pending_dy, 1);

        // Wrong session delta is ignored
        assert!(st
            .push_raw_delta(sid_b, 10, 10, t0 + Duration::from_millis(5))
            .is_none());

        // Switching to sid_b drains pending and fractional remainders
        st.set_session(Some(sid_b), true, 1.0);
        assert_eq!(st.active_session, Some(sid_b));
        assert_eq!(st.pending_dx, 0);
        assert_eq!(st.pending_dy, 0);
        assert_eq!(st.frac_x, 0.0);
        assert_eq!(st.frac_y, 0.0);

        // Old session deltas are now ignored
        assert!(st
            .push_raw_delta(sid_a, 10, 10, t0 + Duration::from_millis(20))
            .is_none());

        // Deactivation drains state
        assert!(st
            .push_raw_delta(sid_b, 4, 4, t0 + Duration::from_millis(20))
            .is_some());
        st.set_session(Some(sid_b), false, 1.0);
        assert_eq!(st.active_session, None);
        assert_eq!(st.pending_dx, 0);
        assert_eq!(st.pending_dy, 0);
        assert_eq!(st.frac_x, 0.0);
        assert_eq!(st.frac_y, 0.0);
    }

    #[test]
    fn c_abi_lock_state_and_emergency_release_transitions() {
        let _guard = C_ABI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sid = SessionID::new_v4();
        let c_sid = CString::new(sid.to_string()).unwrap();

        remoto_set_cursor_lock_state(c_sid.as_ptr(), true, false, true);
        assert!(crate::keyboard::is_cursor_lock_configured());
        assert!(!crate::keyboard::is_cursor_lock_suspended());
        assert!(crate::keyboard::is_relative_mouse_mode_active());

        remoto_set_raw_relative_session(c_sid.as_ptr(), true, 1500);
        {
            let (lock, _) = &*RAW_RELATIVE_STATE;
            let st = lock.lock().unwrap();
            assert_eq!(st.active_session, Some(sid));
            assert!((st.sensitivity - 1.5).abs() < 1e-9);
        }

        // Emergency release clears active raw session and marks lock suspended if configured
        remoto_emergency_release_cursor_lock();
        assert!(crate::keyboard::is_cursor_lock_configured());
        assert!(crate::keyboard::is_cursor_lock_suspended());
        {
            let (lock, _) = &*RAW_RELATIVE_STATE;
            let st = lock.lock().unwrap();
            assert_eq!(st.active_session, None);
            assert_eq!(st.pending_dx, 0);
            assert_eq!(st.pending_dy, 0);
        }

        // Disabling lock clears everything cleanly
        remoto_set_cursor_lock_state(c_sid.as_ptr(), false, false, false);
        assert!(!crate::keyboard::is_cursor_lock_configured());
        assert!(!crate::keyboard::is_cursor_lock_suspended());
        assert!(!crate::keyboard::is_relative_mouse_mode_active());
    }

    #[test]
    fn unrelated_session_dispose_must_not_clobber_active_session_lock_state() {
        let _guard = C_ABI_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let sid_active = SessionID::new_v4();
        let sid_other = SessionID::new_v4();
        let c_active = CString::new(sid_active.to_string()).unwrap();
        let c_other = CString::new(sid_other.to_string()).unwrap();

        // Active session B engages cursor lock + relative Raw Input mode.
        remoto_set_cursor_lock_state(c_active.as_ptr(), true, false, true);
        remoto_set_raw_relative_session(c_active.as_ptr(), true, 1500);

        // Unrelated unlocked session A disposes (CursorLockModel.dispose() sends false, false, false).
        remoto_set_cursor_lock_state(c_other.as_ptr(), false, false, false);

        // Active session B must remain configured, active, and owner of Raw Input state.
        assert_eq!(crate::keyboard::cursor_lock_session_id(), Some(sid_active));
        assert!(crate::keyboard::is_cursor_lock_configured());
        assert!(crate::keyboard::is_relative_mouse_mode_active());
        {
            let (lock, _) = &*RAW_RELATIVE_STATE;
            let st = lock.lock().unwrap();
            assert_eq!(st.active_session, Some(sid_active));
        }

        // Clean up active session B.
        remoto_set_cursor_lock_state(c_active.as_ptr(), false, false, false);
    }
}
