//! Using the dock without a pointer. Win+Shift+D gives the dock keyboard
//! focus (macOS uses Ctrl+F3, which Windows apps already use) and reveals it
//! if it is hidden. Then:
//!
//! - the arrow keys move between icons, and Home and End go to either end;
//! - Enter or Space opens the icon, as a click does (Shift+Enter opens a new
//!   window, as Shift+click does);
//! - the menu key or Shift+F10 opens its menu;
//! - Esc, or Win+Shift+D again, gives focus back to the window that had it.
//!
//! The focused icon is magnified and named as if the pointer rested on it,
//! with the frame a merge shows around it, and screen readers are told (see
//! `crate::accessibility`).

use std::time::Instant;

use anyhow::Result;
use muelle_core::layout::ItemKind;
use muelle_shell::{app_badges::Badge, recycle_bin, tracker};
use windows::Win32::{
    Foundation::{HWND, LPARAM, RECT, WPARAM},
    UI::{
        Input::KeyboardAndMouse::{
            GetFocus, GetKeyState, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, SetFocus,
            VIRTUAL_KEY, VK_APPS, VK_DOWN, VK_END, VK_ESCAPE, VK_F10, VK_HOME, VK_LEFT, VK_RETURN,
            VK_RIGHT, VK_SHIFT, VK_SPACE, VK_UP,
        },
        WindowsAndMessaging::{PostMessageW, SetForegroundWindow, WM_APP},
    },
};

use super::{App, Outside, Role, window_of};
use crate::{accessibility, strings::text};

/// `WM_HOTKEY`'s id for Win+Shift+D.
pub(super) const HOTKEY: i32 = 1;
/// Posted when the input window loses focus: handled once the call that
/// moved focus has returned, since that call may hold the app.
pub(super) const FOCUS_LOST: u32 = WM_APP + 18;

/// The dock has keyboard focus.
pub(super) struct Focus {
    /// The focused dock entry.
    pub(super) index: usize,
    /// The window that had focus before, given back by Esc.
    previous: isize,
}

/// Registers Win+Shift+D on the dock's input window. Another app may own it
/// already; the dock then just has no shortcut.
pub(super) fn register_hotkey(input: HWND) {
    // SAFETY: Registers a hotkey for this thread's own window.
    let registered = unsafe {
        RegisterHotKey(
            Some(input),
            HOTKEY,
            MOD_WIN | MOD_SHIFT | MOD_NOREPEAT,
            u32::from(b'D'),
        )
    };
    if let Err(error) = registered {
        muelle_shell::log::line(&format!("atajo Win+Mayús+D no disponible: {error}"));
    }
}

/// Lets the dock notice focus leaving it (see `FOCUS_LOST`).
pub(super) fn post_focus_lost(input: HWND) {
    // SAFETY: Posting to the dock's own window.
    unsafe {
        let _ = PostMessageW(Some(input), FOCUS_LOST, WPARAM(0), LPARAM(0));
    }
}

/// What a key does with the dock focused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Previous,
    Next,
    First,
    Last,
    Open,
    Menu,
    Leave,
}

fn command(key: VIRTUAL_KEY, shift: bool) -> Option<Command> {
    Some(match key {
        VK_LEFT | VK_UP => Command::Previous,
        VK_RIGHT | VK_DOWN => Command::Next,
        VK_HOME => Command::First,
        VK_END => Command::Last,
        VK_RETURN | VK_SPACE => Command::Open,
        VK_APPS => Command::Menu,
        VK_F10 if shift => Command::Menu,
        VK_ESCAPE => Command::Leave,
        _ => return None,
    })
}

/// The icon `step` icons away from `from`, among `focusable`, stopping at
/// either end.
fn step(focusable: &[usize], from: usize, command: Command) -> Option<usize> {
    let at = focusable.iter().position(|&index| index == from);
    match command {
        Command::First => focusable.first().copied(),
        Command::Last => focusable.last().copied(),
        Command::Previous => at
            .map_or(focusable.last(), |at| focusable.get(at.saturating_sub(1)))
            .copied(),
        Command::Next => at
            .map_or(focusable.first(), |at| {
                focusable.get((at + 1).min(focusable.len().saturating_sub(1)))
            })
            .copied(),
        _ => None,
    }
}

/// What a screen reader says after an icon's name.
fn status(running: bool, badge: Option<Badge>) -> String {
    let mut parts = Vec::new();
    if running {
        parts.push(text().a11y_running.to_owned());
    }
    match badge {
        Some(Badge::Count(count)) => {
            parts.push(text().a11y_notifications.replace("{n}", &count.to_string()));
        }
        Some(Badge::Dot) => parts.push(text().a11y_new_notifications.to_owned()),
        None => {}
    }
    parts.join(", ")
}

impl App {
    /// The entries keyboard focus can rest on: icons, not separators.
    fn focusable(&self) -> Vec<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.kind == ItemKind::Icon && entry.id.is_some())
            .map(|(index, _)| index)
            .collect()
    }

    /// Win+Shift+D: focuses the dock, or gives focus back if it has it.
    pub(super) fn on_hotkey(&mut self) -> Result<()> {
        if self.keyboard.is_some() {
            return self.leave_keyboard(true);
        }
        let Some(&first) = self.focusable().first() else {
            return Ok(());
        };
        let previous = tracker::foreground_window();
        // SAFETY: The hotkey lets this thread take the foreground; both calls
        // take the dock's own window.
        unsafe {
            let _ = SetForegroundWindow(self.input);
            let _ = SetFocus(Some(self.input));
        }
        self.keyboard = Some(Focus {
            index: first,
            previous,
        });
        // Reveal a hidden dock, as the pointer at its edge would.
        self.slide.target = 0.0;
        self.last_frame = Instant::now();
        self.place_windows()?;
        self.focus_icon(first)
    }

    /// A key pressed while the dock has focus.
    pub(super) fn on_key(&mut self, key: u16) -> Result<Option<Outside>> {
        let Some(focus) = &self.keyboard else {
            return Ok(None);
        };
        let index = focus.index;
        // SAFETY: A read-only keyboard state query.
        let shift = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
        let Some(command) = command(VIRTUAL_KEY(key), shift) else {
            return Ok(None);
        };
        match command {
            Command::Open => self.activate_entry(index, None),
            Command::Menu => {
                if self.menu_open {
                    return Ok(None);
                }
                self.close_preview();
                self.close_group_view();
                self.context_menu()
            }
            Command::Leave => {
                self.leave_keyboard(true)?;
                Ok(None)
            }
            movement => {
                if let Some(next) = step(&self.focusable(), index, movement) {
                    self.focus_icon(next)?;
                }
                Ok(None)
            }
        }
    }

    /// A screen reader moved focus to entry `index`.
    pub(super) fn focus_by_automation(&mut self, index: usize) -> Result<()> {
        if !self.focusable().contains(&index) {
            return Ok(());
        }
        if self.keyboard.is_none() {
            return self.on_hotkey().and_then(|()| self.focus_icon(index));
        }
        self.focus_icon(index)
    }

    /// Rests the magnifier on entry `index`, as the pointer would.
    fn focus_icon(&mut self, index: usize) -> Result<()> {
        let Some(stage) = &self.stage else {
            return Ok(());
        };
        let Some(slot) = stage.layout.slots.get(index) else {
            return Ok(());
        };
        self.cursor = slot.rect.x + slot.rect.width / 2.0;
        self.pointed = true;
        self.amount.target = 1.0;
        self.last_frame = Instant::now();
        if let Some(focus) = &mut self.keyboard {
            focus.index = index;
        }
        self.render()?;
        accessibility::focus_entry(Some(index));
        Ok(())
    }

    /// Focus left the dock: by Esc (`restore` gives it back to the window
    /// that had it), or because another window took it.
    pub(super) fn leave_keyboard(&mut self, restore: bool) -> Result<()> {
        let Some(focus) = self.keyboard.take() else {
            return Ok(());
        };
        accessibility::focus_entry(None);
        if self.follow.is_none() {
            self.pointed = false;
            if !self.hovering {
                self.amount.target = 0.0;
                self.last_frame = Instant::now();
            }
        }
        if restore && focus.previous != 0 {
            // SAFETY: The dock is in front, so it may hand the foreground on;
            // a window that has closed since is simply refused.
            unsafe {
                let _ = SetForegroundWindow(HWND(focus.previous as *mut _));
            }
        }
        self.render()?;
        self.hide_if_unused()
    }

    /// See `FOCUS_LOST`: leaves keyboard mode unless focus came back.
    pub(super) fn on_focus_lost(&mut self) -> Result<()> {
        // SAFETY: A read-only query of this thread's focus.
        if self.keyboard.is_none() || unsafe { GetFocus() } == self.input {
            return Ok(());
        }
        self.leave_keyboard(false)
    }

    /// Gives assistive tools the dock's icons, with their screen boxes
    /// `rects` (one per entry).
    pub(super) fn publish_accessibility(&self, rects: &[RECT]) {
        let items = self
            .entries
            .iter()
            .zip(rects)
            .enumerate()
            .filter(|(_, (entry, _))| entry.kind == ItemKind::Icon)
            .filter_map(|(index, (entry, rect))| {
                let id = entry.id.clone()?;
                let name = self.accessible_name(entry);
                let badge = super::feedback::entry_badge(&self.badge_counts, entry);
                Some(accessibility::Item {
                    status: status(entry.running, badge),
                    id,
                    entry: index,
                    name,
                    rect: *rect,
                })
            })
            .collect();
        let hidden = self.slide.value > 0.5;
        accessibility::publish(self.input, text().a11y_dock, items, hidden);
    }

    /// The name the dock shows for `entry` (see `prepare_assets`).
    fn accessible_name(&self, entry: &super::Entry) -> String {
        let name_of = |id: &str| {
            // The recycle bin's icon is cached by whether it is full.
            let variant = match id {
                recycle_bin::PARSING_NAME if self.bin_full => recycle_bin::FULL,
                recycle_bin::PARSING_NAME => recycle_bin::EMPTY,
                _ => "",
            };
            self.icons.peek(id, variant).map_or_else(
                || crate::assets::fallback_name(id),
                |visual| visual.name.clone(),
            )
        };
        let Some(id) = entry.id.as_deref() else {
            return String::new();
        };
        match entry.role {
            Role::Start => text().start.to_owned(),
            Role::Window => window_of(id).map(tracker::title).unwrap_or_default(),
            Role::Group => entry
                .members
                .iter()
                .map(|member| name_of(member))
                .collect::<Vec<_>>()
                .join(", "),
            _ => name_of(id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_stop_at_either_end_and_skip_separators() {
        // Entry 2 is a separator, so it is not focusable.
        let focusable = [0, 1, 3, 4];
        assert_eq!(step(&focusable, 1, Command::Next), Some(3));
        assert_eq!(step(&focusable, 3, Command::Previous), Some(1));
        assert_eq!(step(&focusable, 4, Command::Next), Some(4));
        assert_eq!(step(&focusable, 0, Command::Previous), Some(0));
        assert_eq!(step(&focusable, 3, Command::First), Some(0));
        assert_eq!(step(&focusable, 0, Command::Last), Some(4));
        // An entry that left the dock: start again from an end.
        assert_eq!(step(&focusable, 9, Command::Next), Some(0));
        assert_eq!(step(&[], 0, Command::Next), None);
    }

    #[test]
    fn keys_map_to_commands() {
        assert_eq!(command(VK_LEFT, false), Some(Command::Previous));
        assert_eq!(command(VK_DOWN, false), Some(Command::Next));
        assert_eq!(command(VK_RETURN, true), Some(Command::Open));
        assert_eq!(command(VK_F10, true), Some(Command::Menu));
        assert_eq!(command(VK_F10, false), None);
        assert_eq!(command(VK_APPS, false), Some(Command::Menu));
        assert_eq!(command(VK_ESCAPE, false), Some(Command::Leave));
    }

    #[test]
    fn status_names_running_and_badges() {
        // Other tests may change the language, so compare with the catalog.
        let text = text();
        assert_eq!(status(false, None), "");
        assert_eq!(status(true, None), text.a11y_running);
        assert_eq!(
            status(true, Some(Badge::Count(3))),
            format!(
                "{}, {}",
                text.a11y_running,
                text.a11y_notifications.replace("{n}", "3")
            )
        );
        assert_eq!(status(false, Some(Badge::Dot)), text.a11y_new_notifications);
    }
}
