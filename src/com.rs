//! COM for the shell calls of a thread.

use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};

/// COM on this thread while it lives, as the shell's functions ask for.
pub struct Com(bool);

impl Com {
    pub fn init() -> Com {
        // SAFETY: undone once by `drop`, on the same thread, if it succeeded.
        // It fails if the thread already has COM of the other kind, which
        // serves just as well.
        Com(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: matches the successful call in `init`.
            unsafe { CoUninitialize() };
        }
    }
}
