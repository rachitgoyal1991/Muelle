#![allow(non_upper_case_globals)] // UI Automation ids keep their Windows names.

//! UI Automation for the dock, so Narrator, NVDA and other assistive tools
//! can find its icons: the dock is a toolbar named "Dock", and each icon is a
//! button with the app's name, whether it is running and its badge.
//!
//! UI Automation may call a provider on any thread, while the dock's state
//! lives on its UI thread (see `app::with_app`). So the UI thread publishes a
//! snapshot here (`publish`), the providers only read that snapshot, and
//! anything that changes the dock (`Invoke`, `SetFocus`) is posted back to the
//! UI thread as a message. Nothing is published until a client first asks for
//! the dock (`active`), so without a screen reader this costs nothing.

use std::sync::{
    Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};

use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, VARIANT_FALSE, VARIANT_TRUE, WPARAM},
        System::{
            Com::SAFEARRAY,
            Ole::{SafeArrayCreateVector, SafeArrayPutElement},
            Variant::{VARENUM, VARIANT, VT_BOOL, VT_BSTR, VT_I4},
        },
        UI::{
            Accessibility::{
                IInvokeProvider, IInvokeProvider_Impl, IRawElementProviderFragment,
                IRawElementProviderFragment_Impl, IRawElementProviderFragmentRoot,
                IRawElementProviderFragmentRoot_Impl, IRawElementProviderSimple,
                IRawElementProviderSimple_Impl, NavigateDirection, NavigateDirection_FirstChild,
                NavigateDirection_LastChild, NavigateDirection_NextSibling,
                NavigateDirection_Parent, NavigateDirection_PreviousSibling, ProviderOptions,
                ProviderOptions_ServerSideProvider, UIA_AutomationFocusChangedEventId,
                UIA_AutomationIdPropertyId, UIA_ButtonControlTypeId, UIA_ControlTypePropertyId,
                UIA_E_ELEMENTNOTAVAILABLE, UIA_HasKeyboardFocusPropertyId, UIA_HelpTextPropertyId,
                UIA_InvokePatternId, UIA_IsContentElementPropertyId,
                UIA_IsControlElementPropertyId, UIA_IsEnabledPropertyId,
                UIA_IsKeyboardFocusablePropertyId, UIA_IsOffscreenPropertyId,
                UIA_ItemStatusPropertyId, UIA_NamePropertyId, UIA_PATTERN_ID, UIA_PROPERTY_ID,
                UIA_ToolBarControlTypeId, UiaAppendRuntimeId, UiaClientsAreListening,
                UiaHostProviderFromHwnd, UiaRaiseAutomationEvent, UiaRect,
                UiaReturnRawElementProvider, UiaRootObjectId,
            },
            WindowsAndMessaging::PostMessageW,
        },
    },
    core::{BSTR, Error, HRESULT, IUnknown, IUnknownImpl, Interface, Result, implement},
};

/// Posted to the dock's input window: activate item `wParam`, as a click.
pub(crate) const INVOKE: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 16;
/// Posted to the dock's input window: give item `wParam` keyboard focus.
pub(crate) const FOCUS: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 17;
/// Posted to the dock's input window when a client first asks for the dock:
/// publish what it shows now, without waiting for its next frame.
pub(crate) const PUBLISH: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 19;

/// One dock icon, as assistive tools see it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Item {
    /// The dock entry's id; also the element's automation id.
    pub id: String,
    /// Its index among the dock's entries, separators included.
    pub entry: usize,
    pub name: String,
    /// "running, 3 notifications", or empty.
    pub status: String,
    /// Screen pixels.
    pub rect: RECT,
}

#[derive(Default)]
struct Snapshot {
    /// The dock's input window, which answers `WM_GETOBJECT`.
    hwnd: isize,
    name: String,
    items: Vec<Item>,
    /// Index into `items` of the icon with keyboard focus.
    focus: Option<usize>,
    /// The dock has slid off screen.
    hidden: bool,
}

static SNAPSHOT: Mutex<Snapshot> = Mutex::new(Snapshot {
    hwnd: 0,
    name: String::new(),
    items: Vec::new(),
    focus: None,
    hidden: false,
});
static ACTIVE: AtomicBool = AtomicBool::new(false);

fn snapshot() -> MutexGuard<'static, Snapshot> {
    // A panic aborts the process (`panic = "abort"`), so poisoning is moot.
    SNAPSHOT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether a UI Automation client has asked for the dock, so it is worth
/// keeping the snapshot current.
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Replaces what assistive tools see. Called on the UI thread.
pub(crate) fn publish(hwnd: HWND, name: &str, items: Vec<Item>, hidden: bool) {
    let mut snapshot = snapshot();
    snapshot.hwnd = hwnd.0 as isize;
    if snapshot.name != name {
        snapshot.name = name.to_owned();
    }
    // Keep focus on the same icon when the dock changes around it.
    let focused = snapshot
        .focus
        .and_then(|index| snapshot.items.get(index))
        .map(|item| item.id.clone());
    snapshot.focus = focused.and_then(|id| items.iter().position(|item| item.id == id));
    snapshot.items = items;
    snapshot.hidden = hidden;
}

/// Moves keyboard focus to the item for dock entry `entry` (or nowhere) and
/// tells listening clients. Called on the UI thread.
pub(crate) fn focus_entry(entry: Option<usize>) {
    let (hwnd, item) = {
        let mut snapshot = snapshot();
        let focus =
            entry.and_then(|entry| snapshot.items.iter().position(|item| item.entry == entry));
        if snapshot.focus == focus {
            return;
        }
        snapshot.focus = focus;
        let item = focus.map(|index| (index, snapshot.items[index].id.clone()));
        (snapshot.hwnd, item)
    };
    let Some((index, id)) = item else {
        return;
    };
    // SAFETY: Both calls only read their arguments; the provider is a live
    // COM object.
    unsafe {
        if !UiaClientsAreListening().as_bool() {
            return;
        }
        let provider: IRawElementProviderSimple = Button { hwnd, index, id }.into();
        let _ = UiaRaiseAutomationEvent(&provider, UIA_AutomationFocusChangedEventId);
    }
}

/// Answers `WM_GETOBJECT` for the dock's root element; `None` leaves the
/// message to `DefWindowProcW`.
pub(crate) fn on_get_object(hwnd: HWND, w: WPARAM, l: LPARAM) -> Option<LRESULT> {
    if l.0 as i32 != UiaRootObjectId {
        return None;
    }
    if !ACTIVE.swap(true, Ordering::Relaxed) {
        let _ = post(hwnd.0 as isize, PUBLISH, 0);
    }
    snapshot().hwnd = hwnd.0 as isize;
    let root: IRawElementProviderSimple = Dock {
        hwnd: hwnd.0 as isize,
    }
    .into();
    // SAFETY: Called from the window's own procedure with its own message.
    Some(unsafe { UiaReturnRawElementProvider(hwnd, w, l, &root) })
}

/// Lets UI Automation release the dock's providers when its window closes.
pub(crate) fn on_destroy(hwnd: HWND) {
    // SAFETY: A null provider with zero parameters is the documented release.
    unsafe {
        UiaReturnRawElementProvider(
            hwnd,
            WPARAM(0),
            LPARAM(0),
            None::<&IRawElementProviderSimple>,
        );
    }
}

/* --------------------------------------------------------------- Values */

fn variant_i32(vt: VARENUM, value: i32) -> VARIANT {
    let mut variant = VARIANT::default();
    // SAFETY: Writing the tag and the matching union member of a zeroed VARIANT.
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = vt;
        inner.Anonymous.lVal = value;
    }
    variant
}

fn variant_bool(value: bool) -> VARIANT {
    let mut variant = VARIANT::default();
    // SAFETY: As above, for a VT_BOOL.
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if value { VARIANT_TRUE } else { VARIANT_FALSE };
    }
    variant
}

fn variant_text(value: &str) -> VARIANT {
    let mut variant = VARIANT::default();
    // SAFETY: As above; the VARIANT now owns the BSTR, and the caller frees it.
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BSTR;
        inner.Anonymous.bstrVal = std::mem::ManuallyDrop::new(BSTR::from(value));
    }
    variant
}

/// An empty VARIANT: UI Automation then uses its default for the property.
fn unsupported() -> Result<VARIANT> {
    Ok(VARIANT::default())
}

/// A null interface or array with `S_OK`, as UI Automation expects for
/// "none".
fn none<T>() -> Result<T> {
    Err(Error::empty())
}

/// A small, stable number for an icon's runtime id.
fn runtime_key(id: &str) -> i32 {
    // FNV-1a: the same id always gives the same key.
    let hash = id.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    (hash & 0x7fff_ffff) as i32
}

fn rect_of(rect: RECT) -> UiaRect {
    UiaRect {
        left: f64::from(rect.left),
        top: f64::from(rect.top),
        width: f64::from(rect.right - rect.left),
        height: f64::from(rect.bottom - rect.top),
    }
}

fn post(hwnd: isize, message: u32, index: usize) -> Result<()> {
    // SAFETY: Posting to the dock's own window; a closed window just fails.
    unsafe {
        PostMessageW(
            Some(HWND(hwnd as *mut _)),
            message,
            WPARAM(index),
            LPARAM(0),
        )
    }
}

/* ----------------------------------------------------------------- Dock */

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot
)]
struct Dock {
    hwnd: isize,
}

impl Dock {
    fn button(&self, index: usize) -> Option<IRawElementProviderFragment> {
        let id = snapshot().items.get(index)?.id.clone();
        Some(
            Button {
                hwnd: self.hwnd,
                index,
                id,
            }
            .into(),
        )
    }
}

impl IRawElementProviderSimple_Impl for Dock_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }

    fn GetPatternProvider(&self, _: UIA_PATTERN_ID) -> Result<IUnknown> {
        none()
    }

    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> Result<VARIANT> {
        match property {
            UIA_ControlTypePropertyId => Ok(variant_i32(VT_I4, UIA_ToolBarControlTypeId.0)),
            UIA_NamePropertyId => Ok(variant_text(&snapshot().name)),
            UIA_AutomationIdPropertyId => Ok(variant_text("MuelleDock")),
            UIA_IsOffscreenPropertyId => Ok(variant_bool(snapshot().hidden)),
            _ => unsupported(),
        }
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        // SAFETY: The dock's own window; the host supplies its frame and id.
        unsafe { UiaHostProviderFromHwnd(HWND(self.hwnd as *mut _)) }
    }
}

impl IRawElementProviderFragment_Impl for Dock_Impl {
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        let count = snapshot().items.len();
        let index = match direction {
            NavigateDirection_FirstChild => 0,
            NavigateDirection_LastChild => count.wrapping_sub(1),
            _ => return none(),
        };
        self.button(index).map_or_else(none, Ok)
    }

    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        // The host window's provider gives the root its runtime id.
        Ok(std::ptr::null_mut())
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        // The host window's provider gives the root its bounds.
        Ok(UiaRect::default())
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        Ok(self.to_interface())
    }
}

impl IRawElementProviderFragmentRoot_Impl for Dock_Impl {
    fn ElementProviderFromPoint(&self, x: f64, y: f64) -> Result<IRawElementProviderFragment> {
        let index = snapshot().items.iter().position(|item| {
            let r = item.rect;
            x >= f64::from(r.left)
                && x < f64::from(r.right)
                && y >= f64::from(r.top)
                && y < f64::from(r.bottom)
        });
        match index.and_then(|index| self.button(index)) {
            Some(button) => Ok(button),
            None => Ok(self.to_interface()),
        }
    }

    fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
        let focus = snapshot().focus;
        focus
            .and_then(|index| self.button(index))
            .map_or_else(none, Ok)
    }
}

/* --------------------------------------------------------------- Button */

#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IInvokeProvider
)]
struct Button {
    hwnd: isize,
    index: usize,
    /// The entry this element was made for: if the dock has changed so that
    /// another icon sits at `index`, the element is gone.
    id: String,
}

impl Button {
    fn item(&self) -> Result<Item> {
        snapshot()
            .items
            .get(self.index)
            .filter(|item| item.id == self.id)
            .cloned()
            .ok_or_else(|| Error::from(HRESULT(UIA_E_ELEMENTNOTAVAILABLE as i32)))
    }

    fn sibling(&self, index: usize) -> Result<IRawElementProviderFragment> {
        let Some(id) = snapshot().items.get(index).map(|item| item.id.clone()) else {
            return none();
        };
        Ok(Button {
            hwnd: self.hwnd,
            index,
            id,
        }
        .into())
    }
}

impl IRawElementProviderSimple_Impl for Button_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        Ok(ProviderOptions_ServerSideProvider)
    }

    fn GetPatternProvider(&self, pattern: UIA_PATTERN_ID) -> Result<IUnknown> {
        if pattern == UIA_InvokePatternId {
            return self.to_interface::<IInvokeProvider>().cast();
        }
        none()
    }

    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let item = self.item()?;
        match property {
            UIA_ControlTypePropertyId => Ok(variant_i32(VT_I4, UIA_ButtonControlTypeId.0)),
            UIA_NamePropertyId => Ok(variant_text(&item.name)),
            UIA_AutomationIdPropertyId => Ok(variant_text(&item.id)),
            UIA_HelpTextPropertyId | UIA_ItemStatusPropertyId => Ok(variant_text(&item.status)),
            UIA_IsKeyboardFocusablePropertyId
            | UIA_IsEnabledPropertyId
            | UIA_IsControlElementPropertyId
            | UIA_IsContentElementPropertyId => Ok(variant_bool(true)),
            UIA_HasKeyboardFocusPropertyId => {
                Ok(variant_bool(snapshot().focus == Some(self.index)))
            }
            UIA_IsOffscreenPropertyId => Ok(variant_bool(snapshot().hidden)),
            _ => unsupported(),
        }
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        none()
    }
}

impl IRawElementProviderFragment_Impl for Button_Impl {
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        match direction {
            NavigateDirection_Parent => Ok(Dock { hwnd: self.hwnd }.into()),
            NavigateDirection_NextSibling => self.sibling(self.index + 1),
            NavigateDirection_PreviousSibling => match self.index.checked_sub(1) {
                Some(index) => self.sibling(index),
                None => none(),
            },
            _ => none(),
        }
    }

    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        let id = [UiaAppendRuntimeId as i32, runtime_key(&self.id)];
        // SAFETY: A new two-element vector of VT_I4, filled in bounds; the
        // caller takes ownership of it.
        unsafe {
            let array = SafeArrayCreateVector(VT_I4, 0, id.len() as u32);
            if array.is_null() {
                return Err(Error::from(windows::Win32::Foundation::E_OUTOFMEMORY));
            }
            for (at, value) in (0..).zip(&id) {
                SafeArrayPutElement(array, &at, std::ptr::from_ref(value).cast())?;
            }
            Ok(array)
        }
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        let item = self.item()?;
        if snapshot().hidden {
            return Ok(UiaRect::default());
        }
        Ok(rect_of(item.rect))
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> Result<()> {
        let item = self.item()?;
        post(self.hwnd, FOCUS, item.entry)
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        Ok(Dock { hwnd: self.hwnd }.into())
    }
}

impl IInvokeProvider_Impl for Button_Impl {
    fn Invoke(&self) -> Result<()> {
        let item = self.item()?;
        post(self.hwnd, INVOKE, item.entry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_keys_are_stable_and_positive() {
        let key = runtime_key("shell:AppsFolder\\Microsoft.WindowsCalculator");
        assert_eq!(
            key,
            runtime_key("shell:AppsFolder\\Microsoft.WindowsCalculator")
        );
        assert!(key >= 0);
        assert_ne!(key, runtime_key("muelle:start"));
    }

    #[test]
    fn focus_follows_the_same_icon_when_the_dock_changes() {
        let item = |id: &str, entry| Item {
            id: id.to_owned(),
            entry,
            name: id.to_owned(),
            status: String::new(),
            rect: RECT::default(),
        };
        publish(
            HWND::default(),
            "Dock",
            vec![item("a", 0), item("b", 1)],
            false,
        );
        focus_entry(Some(1));
        assert_eq!(snapshot().focus, Some(1));
        publish(
            HWND::default(),
            "Dock",
            vec![item("new", 0), item("a", 1), item("b", 2)],
            false,
        );
        assert_eq!(snapshot().focus, Some(2));
        publish(HWND::default(), "Dock", vec![item("a", 0)], false);
        assert_eq!(snapshot().focus, None);
    }
}
