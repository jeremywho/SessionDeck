//! Hears the end of the Windows session in a process with no console and no UI
//! (`Daemon/ShutdownFreeze.cs`): one hidden, zero-size top-level window on a thread of its own. A
//! GUI-subsystem process is sent `WM_QUERYENDSESSION`, not `CTRL_SHUTDOWN_EVENT`, and only top-level
//! windows get it (a message-only window does not), so this is the smallest thing that does. The
//! window is never shown, so the compositor never draws it.

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub const WM_DESTROY: u32 = 0x0002;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_QUERYENDSESSION: u32 = 0x0011;
pub const WM_ENDSESSION: u32 = 0x0016;

pub type FreezeFn = Arc<dyn Fn() + Send + Sync>;

struct Inner {
    thread: Option<JoinHandle<()>>,
    done: Option<mpsc::Receiver<()>>,
    hwnd: isize,
    disposed: bool,
}

pub struct ShutdownFreeze {
    freeze: FreezeFn,
    class_name: String,
    gate: Mutex<Inner>,
}

impl ShutdownFreeze {
    /// `freeze` is what the session's end sets off: the daemon passes the registry's freeze.
    pub fn new(freeze: FreezeFn) -> Self {
        Self {
            freeze,
            class_name: format!("SessionDeckShutdownFreeze_{}", uuid::Uuid::new_v4().simple()),
            gate: Mutex::new(Inner { thread: None, done: None, hwnd: 0, disposed: false }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.gate.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The hidden window, once `start` has made it; 0 before.
    pub fn window(&self) -> isize {
        self.lock().hwnd
    }

    /// Make the window and start listening. Returns whether the window exists.
    pub fn start(&self) -> bool {
        let mut inner = self.lock();
        if inner.disposed {
            return false;
        }
        if inner.thread.is_some() {
            return inner.hwnd != 0;
        }
        let (ready_tx, ready_rx) = mpsc::channel::<isize>();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let freeze = self.freeze.clone();
        let class_name = self.class_name.clone();
        let spawned = std::thread::Builder::new().name("shutdown-freeze".into()).spawn(move || {
            pump::run(&class_name, freeze, ready_tx);
            let _ = done_tx.send(());
        });
        match spawned {
            Ok(handle) => {
                inner.thread = Some(handle);
                inner.done = Some(done_rx);
            }
            Err(e) => {
                crate::paths::log_error(&format!("shutdown-freeze thread: {e}"));
                return false;
            }
        }
        inner.hwnd = ready_rx.recv_timeout(Duration::from_secs(5)).unwrap_or(0);
        inner.hwnd != 0
    }

    pub fn dispose(&self) {
        let (thread, done, hwnd) = {
            let mut inner = self.lock();
            if inner.disposed {
                return;
            }
            inner.disposed = true;
            let hwnd = std::mem::take(&mut inner.hwnd);
            (inner.thread.take(), inner.done.take(), hwnd)
        };
        if hwnd != 0 {
            pump::close(hwnd);
        }
        if let (Some(thread), Some(done)) = (thread, done)
            && done.recv_timeout(Duration::from_secs(2)).is_ok()
        {
            let _ = thread.join();
        }
    }
}

impl Drop for ShutdownFreeze {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn run_freeze(freeze: &FreezeFn) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| freeze())).is_err() {
        crate::paths::log_error("shutdown-freeze: the freeze panicked");
    }
}

#[cfg(windows)]
mod pump {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::sync::mpsc;

    use super::{FreezeFn, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_QUERYENDSESSION, run_freeze};

    type WndProc = unsafe extern "system" fn(isize, u32, usize, isize) -> isize;

    #[repr(C)]
    struct WndClassExW {
        cb_size: u32,
        style: u32,
        lpfn_wnd_proc: Option<WndProc>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: isize,
        h_icon: isize,
        h_cursor: isize,
        hbr_background: isize,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
        h_icon_sm: isize,
    }

    #[repr(C)]
    struct Msg {
        hwnd: isize,
        message: u32,
        w_param: usize,
        l_param: isize,
        time: u32,
        pt_x: i32,
        pt_y: i32,
        l_private: u32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn RegisterClassExW(wc: *const WndClassExW) -> u16;
        fn UnregisterClassW(class_name: *const u16, instance: isize) -> i32;
        #[allow(clippy::too_many_arguments)]
        fn CreateWindowExW(
            ex_style: u32,
            class_name: *const u16,
            window_name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            width: i32,
            height: i32,
            parent: isize,
            menu: isize,
            instance: isize,
            param: *mut c_void,
        ) -> isize;
        fn DefWindowProcW(hwnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize;
        fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
        fn TranslateMessage(msg: *const Msg) -> i32;
        fn DispatchMessageW(msg: *const Msg) -> isize;
        fn PostMessageW(hwnd: isize, msg: u32, w_param: usize, l_param: isize) -> i32;
        fn DestroyWindow(hwnd: isize) -> i32;
        fn PostQuitMessage(exit_code: i32);
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> isize;
    }

    thread_local! {
        /// The window's procedure runs on the thread that made it, so the freeze lives there.
        static FREEZE: RefCell<Option<FreezeFn>> = const { RefCell::new(None) };
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn wnd_proc(hwnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize {
        match msg {
            WM_QUERYENDSESSION => {
                freeze_here();
                1
            }
            WM_ENDSESSION => {
                if w_param != 0 {
                    freeze_here();
                }
                0
            }
            WM_CLOSE => {
                // SAFETY: hwnd is the window this procedure was called for, on its own thread.
                unsafe { DestroyWindow(hwnd) };
                0
            }
            WM_DESTROY => {
                // SAFETY: ends this thread's message loop; no pointers involved.
                unsafe { PostQuitMessage(0) };
                0
            }
            // SAFETY: the arguments are the ones the system passed to this procedure.
            _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
        }
    }

    fn freeze_here() {
        let freeze = FREEZE.with(|f| f.borrow().clone());
        if let Some(freeze) = freeze {
            run_freeze(&freeze);
        }
    }

    pub(super) fn run(class_name: &str, freeze: FreezeFn, ready: mpsc::Sender<isize>) {
        FREEZE.with(|f| *f.borrow_mut() = Some(freeze));
        let class = wide(class_name);
        let title = wide("SessionDeck daemon");
        // SAFETY: a null name asks for this process's own module handle.
        let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
        let wc = WndClassExW {
            cb_size: std::mem::size_of::<WndClassExW>() as u32,
            style: 0,
            lpfn_wnd_proc: Some(wnd_proc),
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: instance,
            h_icon: 0,
            h_cursor: 0,
            hbr_background: 0,
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: class.as_ptr(),
            h_icon_sm: 0,
        };
        // SAFETY: wc and the class name it points to outlive the call.
        if unsafe { RegisterClassExW(&wc) } == 0 {
            crate::paths::log_error(&format!("shutdown-freeze RegisterClassExW: {}", std::io::Error::last_os_error()));
            let _ = ready.send(0);
            return;
        }
        // SAFETY: the class was registered above; a null parent makes a top-level window, which is
        // what WM_QUERYENDSESSION is sent to. Style 0 without WS_VISIBLE is never shown.
        let hwnd = unsafe { CreateWindowExW(0, class.as_ptr(), title.as_ptr(), 0, 0, 0, 0, 0, 0, 0, instance, std::ptr::null_mut()) };
        if hwnd == 0 {
            crate::paths::log_error(&format!("shutdown-freeze CreateWindowExW: {}", std::io::Error::last_os_error()));
            // SAFETY: unregisters the class this thread registered.
            unsafe { UnregisterClassW(class.as_ptr(), instance) };
            let _ = ready.send(0);
            return;
        }
        let _ = ready.send(hwnd);
        let mut msg = Msg { hwnd: 0, message: 0, w_param: 0, l_param: 0, time: 0, pt_x: 0, pt_y: 0, l_private: 0 };
        // SAFETY: msg is a valid, writable MSG for each call.
        while unsafe { GetMessageW(&mut msg, 0, 0, 0) } > 0 {
            // SAFETY: msg was filled in by GetMessageW.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // SAFETY: the window is gone; this unregisters the class this thread registered.
        unsafe { UnregisterClassW(class.as_ptr(), instance) };
    }

    pub(super) fn close(hwnd: isize) {
        // SAFETY: posting to a window handle that may already be gone fails harmlessly.
        unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
    }
}

#[cfg(not(windows))]
mod pump {
    use std::sync::mpsc;

    use super::FreezeFn;

    pub(super) fn run(_class_name: &str, _freeze: FreezeFn, ready: mpsc::Sender<isize>) {
        let _ = ready.send(0);
    }

    pub(super) fn close(_hwnd: isize) {}
}

#[cfg(all(test, windows))]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SendMessageW(hwnd: isize, msg: u32, w_param: usize, l_param: isize) -> isize;
        fn IsWindowVisible(hwnd: isize) -> i32;
        fn GetParent(hwnd: isize) -> isize;
    }

    #[test]
    fn the_session_end_freezes_once_asked_and_again_only_when_it_really_ends() {
        let frozen = Arc::new(AtomicUsize::new(0));
        let counter = frozen.clone();
        let freeze = ShutdownFreeze::new(Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        assert!(freeze.start());
        assert!(freeze.start());
        let hwnd = freeze.window();
        assert_ne!(hwnd, 0);
        // SAFETY: hwnd is the live window `start` made; these only read or send to it.
        unsafe {
            assert_eq!(IsWindowVisible(hwnd), 0);
            assert_eq!(GetParent(hwnd), 0);
            assert_eq!(SendMessageW(hwnd, WM_QUERYENDSESSION, 0, 0), 1);
            assert_eq!(frozen.load(Ordering::SeqCst), 1);
            SendMessageW(hwnd, WM_ENDSESSION, 0, 0);
            assert_eq!(frozen.load(Ordering::SeqCst), 1);
            SendMessageW(hwnd, WM_ENDSESSION, 1, 0);
            assert_eq!(frozen.load(Ordering::SeqCst), 2);
        }
        freeze.dispose();
        assert_eq!(freeze.window(), 0);
        assert!(!freeze.start());
    }

    #[test]
    fn a_freeze_that_panics_does_not_take_the_window_down() {
        let freeze = ShutdownFreeze::new(Arc::new(|| panic!("boom")));
        assert!(freeze.start());
        // SAFETY: hwnd is the live window `start` made.
        assert_eq!(unsafe { SendMessageW(freeze.window(), WM_QUERYENDSESSION, 0, 0) }, 1);
        // SAFETY: as above; the window still answers.
        assert_eq!(unsafe { SendMessageW(freeze.window(), WM_QUERYENDSESSION, 0, 0) }, 1);
    }
}
