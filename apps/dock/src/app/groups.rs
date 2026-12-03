//! Opening groups and stacks, and coordinating their detached input/drag
//! windows.

use anyhow::Result;
use muelle_core::magnify::magnify;
use windows::Win32::{
    Foundation::POINT,
    UI::{Input::KeyboardAndMouse::SetCapture, WindowsAndMessaging::SetTimer},
};

use crate::{
    assets::fallback_name,
    group_view::{DragGhost, GroupItem, GroupView, Placement, Released},
    menu,
    scene::Theme,
};

use super::{
    App, DRAG_POLL_MS, DRAG_TIMER, Dragging, HIDE_DELAY_MS, HIDE_TIMER, MAIN_WINDOW, MenuRequest,
    MenuTarget, Outside, Role,
};

impl App {
    /// Unfolds the group `id` beside its icon, away from the screen edge.
    pub(super) fn open_group_view(&mut self, id: &str) -> Result<()> {
        let items = match &self.stage {
            Some(stage) => self.group_items(id, stage.icon.round() as u32),
            None => return Ok(()),
        };
        self.unfold(id, &items, false)
    }

    /// Starts reading the stack `folder`'s files; it unfolds when they are
    /// ready (`stack_loaded`). Previews are read as large as the view draws
    /// them.
    pub(super) fn request_stack(&mut self, folder: String) {
        self.close_preview();
        self.close_group_view();
        let Some(stage) = &self.stage else {
            return;
        };
        let side = stage.icon.round() as u32;
        let window = windows::Win32::Foundation::HWND(
            MAIN_WINDOW.load(std::sync::atomic::Ordering::Relaxed) as *mut _,
        );
        crate::stack::load(folder.clone(), side, window);
        self.stack_request = Some(folder);
    }

    /// The files of the stack clicked last are ready: it unfolds, unless
    /// something else happened on the dock meanwhile.
    pub(super) fn stack_loaded(&mut self) -> Result<()> {
        let Some(loaded) = crate::stack::take() else {
            return Ok(());
        };
        if self.stack_request.as_deref() != Some(loaded.folder.as_str())
            || self.group_view.is_some()
            || self.drag.is_some()
            || self.menu_open
        {
            return Ok(());
        }
        self.stack_request = None;
        let Some(side) = self.stage.as_ref().map(|stage| stage.icon.round() as u32) else {
            return Ok(());
        };
        let mut items = Vec::with_capacity(loaded.files.len() + 1);
        for file in loaded.files {
            let icon = file
                .image
                .and_then(|image| {
                    let fitted = side.min(image.width.max(image.height)).max(1);
                    self.gfx
                        .icon_brush(&image, fitted)
                        .inspect_err(|error| eprintln!("muelle: pila: {error:#}"))
                        .ok()
                })
                .or_else(|| self.placeholder.clone());
            items.push(GroupItem {
                id: file.path,
                name: file.name,
                icon,
                running: false,
            });
        }
        // Last, as macOS's "Open in Finder": the folder itself, with the
        // dock's own icon for it.
        let folder_icon = self
            .icons
            .get(&loaded.folder, "")
            .and_then(|visual| {
                self.gfx
                    .icon_brush(&visual.icon, side.min(visual.icon.width))
                    .ok()
            })
            .or_else(|| self.placeholder.clone());
        items.push(GroupItem {
            id: loaded.folder.clone(),
            name: crate::strings::text().open_in_explorer.replace('&', ""),
            icon: folder_icon,
            running: false,
        });
        self.unfold(&loaded.folder, &items, true)
    }

    /// Pins `folder` as a stack, at the end of the stacks. Only that
    /// preference changes on disk: Settings owns the others.
    pub(super) fn add_stack(&mut self, folder: String) -> Result<()> {
        if self
            .config
            .stacks
            .iter()
            .any(|stack| stack.eq_ignore_ascii_case(&folder))
        {
            return Ok(());
        }
        let saved = muelle_config::update(&muelle_config::default_path(), |saved| {
            let mut saved = saved.unwrap_or_else(|| self.config.clone());
            if !saved
                .stacks
                .iter()
                .any(|stack| stack.eq_ignore_ascii_case(&folder))
            {
                saved.stacks.push(folder.clone());
            }
            Ok(saved)
        })?;
        self.config.stacks = saved.stacks;
        self.refresh()
    }

    /// Takes the stack `folder` out of the dock; the folder is untouched.
    pub(super) fn remove_stack(&mut self, folder: &str) -> Result<()> {
        if self
            .group_view
            .as_ref()
            .is_some_and(|view| view.stack && view.group_id == folder)
        {
            self.close_group_view();
        }
        let saved = muelle_config::update(&muelle_config::default_path(), |saved| {
            let mut saved = saved.unwrap_or_else(|| self.config.clone());
            saved.stacks.retain(|stack| stack != folder);
            Ok(saved)
        })?;
        self.config.stacks = saved.stacks;
        self.refresh()
    }

    /// Unfolds `items` beside the dock icon `id`: a group's apps, or a
    /// stack's files.
    fn unfold(&mut self, id: &str, items: &[GroupItem], stack: bool) -> Result<()> {
        self.close_preview();
        self.close_group_view();
        let Some(stage) = &self.stage else {
            return Ok(());
        };
        let Some(index) = self
            .entries
            .iter()
            .position(|entry| entry.id.as_deref() == Some(id))
        else {
            return Ok(());
        };
        let state = magnify(
            &stage.layout,
            self.cursor,
            self.amount.value,
            &stage.magnifier,
        );
        let Some(rect) = state.rects.get(index) else {
            return Ok(());
        };
        let anchor = stage.screen_rect(*rect);
        let (icon, scale) = (stage.icon.round(), stage.scale);
        let theme = Theme::new(stage.key.look);
        // The dock's own display, which a hidden dock can move between.
        let (screen, edge) = (stage.key.screen, stage.frame.edge);
        let mut view = GroupView::show(
            &self.gfx,
            id.to_owned(),
            items,
            &Placement {
                anchor,
                screen,
                edge,
                scale,
                icon,
                theme,
                dock: self.input,
            },
        )?;
        view.stack = stack;
        self.group_view = Some(view);
        self.sync_badge_visuals()?;
        self.render()
    }

    /// The apps of the group `id`, drawn `side` pixels wide.
    pub(super) fn group_items(&mut self, id: &str, side: u32) -> Vec<GroupItem> {
        let apps = self
            .roster
            .group(id)
            .map(|group| group.apps.clone())
            .unwrap_or_default();
        let mut items = Vec::with_capacity(apps.len());
        for app in apps {
            let visual = self.icons.get(&app, "");
            let icon = visual
                .and_then(|visual| {
                    self.gfx
                        .icon_brush(&visual.icon, side.min(visual.icon.width))
                        .inspect_err(|error| eprintln!("muelle: icono de `{app}`: {error:#}"))
                        .ok()
                })
                .or_else(|| self.placeholder.clone());
            let name = visual.map_or_else(|| fallback_name(&app), |visual| visual.name.clone());
            items.push(GroupItem {
                running: self.roster.is_running(&app),
                id: app,
                name,
                icon,
            });
        }
        items
    }

    pub(super) fn close_group_view(&mut self) {
        if self.group_view.take().is_some()
            && self.config.hides_automatically()
            && !self.hovering
            && self.drag.is_none()
        {
            // SAFETY: Timer on our own window.
            unsafe { SetTimer(Some(self.input), HIDE_TIMER, HIDE_DELAY_MS, None) };
        }
    }

    /// The pointer moved over the unfolded group: past the drag threshold,
    /// the app pressed leaves the group.
    pub(super) fn group_view_moved(&mut self) -> Result<()> {
        let Some(view) = &mut self.group_view else {
            return Ok(());
        };
        // A stack's files stay in their folder.
        if !view.stack
            && let Some((id, point)) = view.drag_started()?
        {
            return self.start_group_drag(id, point);
        }
        view.update()
    }

    /// An app dragged out of an unfolded group: it leaves the group for the
    /// dock, right after the group, and the drag goes on as a dock drag. So
    /// it can be placed among the icons or dropped on another group, and
    /// released anywhere else it simply stays out of the group.
    pub(super) fn start_group_drag(&mut self, id: String, point: POINT) -> Result<()> {
        // Closing the view also releases the mouse it held.
        self.close_group_view();
        if !self.roster.ungroup(&id) {
            return Ok(());
        }
        let side = self.stage.as_ref().map_or(48.0, |stage| {
            (stage.icon * stage.magnifier.max_scale).round()
        });
        let brush = self
            .icons
            .get(&id, "")
            .and_then(|visual| {
                self.gfx
                    .icon_brush(&visual.icon, (side as u32).min(visual.icon.width))
                    .ok()
            })
            .or_else(|| self.placeholder.clone());
        self.ghost = brush.and_then(|brush| {
            DragGhost::show(&self.gfx, &brush, side, point)
                .inspect_err(|error| eprintln!("muelle: icono arrastrado: {error:#}"))
                .ok()
        });
        self.press = None;
        self.drag = Some(Dragging {
            id,
            point,
            removing: false,
            merge: None,
            from_group: true,
        });
        self.refresh()?;
        if let Some(stage) = &self.stage {
            self.cursor = stage.to_dock(point).0;
        }
        // SAFETY: Capture keeps mouse input while dragging outside the dock.
        unsafe {
            SetCapture(self.input);
            SetTimer(Some(self.input), DRAG_TIMER, DRAG_POLL_MS, None);
        }
        self.drag_to(point)
    }

    pub(super) fn group_view_released(&mut self) -> Result<Option<Outside>> {
        let Some(view) = &mut self.group_view else {
            return Ok(None);
        };
        let stack = view.stack;
        Ok(match view.release()? {
            // A file, or the folder itself, opens as from Explorer.
            Released::Item(id) if stack => {
                self.close_group_view();
                Some(Outside::Open(id))
            }
            Released::Item(id) => {
                self.close_group_view();
                self.click_app(id)
            }
            Released::Dismiss => {
                self.close_group_view();
                None
            }
            Released::Nothing => None,
        })
    }

    /// Right-click on an app in an unfolded group: that app's dock menu.
    pub(super) fn group_view_menu(&mut self) -> Result<Option<Outside>> {
        let Some(view) = &self.group_view else {
            return Ok(None);
        };
        let hit = view.item_at_cursor()?;
        let stack = view.stack;
        self.close_group_view();
        let Some((id, rect)) = hit else {
            return Ok(None);
        };
        // An app's menu means nothing for a file: show it in its folder.
        if stack {
            return Ok(Some(Outside::Reveal(id)));
        }
        let windows = self.windows_of(&id);
        let (items, end_task, jump) = self.entry_menu(&id, Role::App, &windows);
        let gap = self
            .stage
            .as_ref()
            .map_or(0, |stage| (stage.gap / 2.0).round() as i32);
        let anchor = POINT {
            x: (rect.left + rect.right) / 2,
            y: rect.top - gap,
        };
        self.render()?;
        Ok(Some(Outside::Menu(MenuRequest {
            gfx: self.gfx.clone(),
            target: MenuTarget::Entry {
                id,
                role: Role::App,
                windows,
                end_task,
                jump,
            },
            items,
            anchor,
            placement: menu::Placement::Above,
            look: crate::appearance::current(),
        })))
    }
}
