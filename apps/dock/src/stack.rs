//! Stacks, as on macOS: a folder pinned at the right of the dock whose
//! newest files unfold above it as a fan or, when many, a grid (drawn by
//! `group_view`). A file opens with a click; the last item opens the folder.
//!
//! Listing the folder and drawing previews read the disk and call shell
//! extensions, so they run on a short-lived thread of their own, as the
//! folder menu's would block the dock otherwise. The dock opens the stack
//! when it is told the files are ready; a newer request makes an older one's
//! result go unused.

use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};

use muelle_shell::{folder, icons, icons::IconImage};
use windows::Win32::{
    Foundation::{HWND, LPARAM, WPARAM},
    System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize},
    UI::WindowsAndMessaging::{PostMessageW, WM_APP},
};

/// Posted to the dock's window when a stack's files are ready.
pub const STACK_LOADED: u32 = WM_APP + 36;
/// The most files a stack shows; the folder itself has the rest.
pub const MOST: usize = 30;

/// One file of a stack.
pub struct File {
    pub path: String,
    pub name: String,
    /// Its thumbnail or icon, as Explorer shows it.
    pub image: Option<IconImage>,
}

/// A stack's newest files, for the request that asked for them.
pub struct Loaded {
    pub folder: String,
    request: u64,
    pub files: Vec<File>,
}

static REQUEST: AtomicU64 = AtomicU64::new(0);
static READY: Mutex<Option<Loaded>> = Mutex::new(None);

/// Starts reading `folder`'s newest files, with previews `side` pixels wide;
/// `notify` hears when they are ready (see `take`).
pub fn load(folder: String, side: u32, notify: HWND) {
    let request = REQUEST.fetch_add(1, Ordering::Relaxed) + 1;
    let notify = notify.0 as isize;
    let spawned = std::thread::Builder::new()
        .name("muelle-stack".into())
        .spawn(move || {
            // SAFETY: This thread's own apartment, balanced below once every
            // shell object is released.
            let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            let files = folder::newest(&folder, MOST)
                .inspect_err(|error| eprintln!("muelle: pila `{folder}`: {error}"))
                .unwrap_or_default()
                .into_iter()
                .map(|item| File {
                    image: icons::preview(&item.path, side),
                    path: item.path,
                    name: item.name,
                })
                .collect();
            if com.is_ok() {
                // SAFETY: Balances the successful initialization above.
                unsafe { CoUninitialize() };
            }
            if REQUEST.load(Ordering::Relaxed) != request {
                return;
            }
            if let Ok(mut ready) = READY.lock() {
                *ready = Some(Loaded {
                    folder,
                    request,
                    files,
                });
            }
            // SAFETY: A notification with no payload to the dock's window.
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(notify as *mut _)),
                    STACK_LOADED,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        });
    if let Err(error) = spawned {
        eprintln!("muelle: pila: {error}");
    }
}

/// The files of the latest request, once ready; `None` for an older one.
pub fn take() -> Option<Loaded> {
    let loaded = READY.lock().ok()?.take()?;
    (loaded.request == REQUEST.load(Ordering::Relaxed)).then_some(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "Reads a temporary folder through the shell and posts to a window"]
    fn a_stack_lists_its_newest_files_with_previews_and_drops_stale_requests() -> anyhow::Result<()>
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, MSG, PM_REMOVE, PeekMessageW,
        };
        let root = std::env::temp_dir().join(format!("muelle-stack-view-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("notes.txt"), b"x")?;
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(root.join("report.txt"), b"x")?;
        // SAFETY: A message-only test window on this thread.
        let window = unsafe {
            CreateWindowExW(
                Default::default(),
                windows::core::w!("STATIC"),
                None,
                Default::default(),
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )?
        };
        let folder = root.to_string_lossy().into_owned();
        load("C:\\a folder that is not there".into(), 48, window);
        load(folder.clone(), 48, window);
        let mut loaded = None;
        for _ in 0..200 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let mut msg = MSG::default();
            // SAFETY: Drains this thread's queue.
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                if msg.message == STACK_LOADED {
                    loaded = loaded.or_else(take);
                }
            }
            if loaded.is_some() {
                break;
            }
        }
        // SAFETY: Our own window.
        unsafe {
            let _ = DestroyWindow(window);
        }
        let _ = std::fs::remove_dir_all(&root);
        let loaded = loaded.ok_or_else(|| anyhow::anyhow!("the stack never loaded"))?;
        assert_eq!(loaded.folder, folder, "the first, stale request is dropped");
        let names: Vec<bool> = loaded
            .files
            .iter()
            .map(|file| file.path.ends_with("report.txt"))
            .collect();
        assert_eq!(names, [true, false], "newest first");
        assert!(loaded.files.iter().all(|file| file.image.is_some()));
        assert!(take().is_none(), "taken once");
        Ok(())
    }
}
