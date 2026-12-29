use std::ops::Deref;

use sctk::globals::GlobalData;
use sctk::reexports::client::{Connection, Proxy, QueueHandle};

use sctk::reexports::client::globals::{BindError, GlobalList};
use sctk::reexports::client::protocol::wl_surface::WlSurface;
use sctk::reexports::client::{delegate_dispatch, Dispatch};
use sctk::reexports::protocols::wp::text_input::zv3::client::zwp_text_input_manager_v3::ZwpTextInputManagerV3;
use sctk::reexports::protocols::wp::text_input::zv3::client::zwp_text_input_v3::{
    ContentHint, ContentPurpose, Event as TextInputEvent, ZwpTextInputV3,
};

use crate::event::{Ime, WindowEvent};
use crate::platform_impl::wayland;
use crate::platform_impl::wayland::state::WinitState;
use crate::window::ImePurpose;

pub struct TextInputState {
    text_input_manager: ZwpTextInputManagerV3,
}

impl TextInputState {
    pub fn new(
        globals: &GlobalList,
        queue_handle: &QueueHandle<WinitState>,
    ) -> Result<Self, BindError> {
        let text_input_manager = globals.bind(queue_handle, 1..=1, GlobalData)?;
        Ok(Self { text_input_manager })
    }
}

impl Deref for TextInputState {
    type Target = ZwpTextInputManagerV3;

    fn deref(&self) -> &Self::Target {
        &self.text_input_manager
    }
}

impl Dispatch<ZwpTextInputManagerV3, GlobalData, WinitState> for TextInputState {
    fn event(
        _state: &mut WinitState,
        _proxy: &ZwpTextInputManagerV3,
        _event: <ZwpTextInputManagerV3 as Proxy>::Event,
        _data: &GlobalData,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
    }
}

impl Dispatch<ZwpTextInputV3, TextInputData, WinitState> for TextInputState {
    fn event(
        state: &mut WinitState,
        text_input: &ZwpTextInputV3,
        event: <ZwpTextInputV3 as Proxy>::Event,
        data: &TextInputData,
        _conn: &Connection,
        _qhandle: &QueueHandle<WinitState>,
    ) {
        let windows = state.windows.get_mut();
        let mut text_input_data = data.inner.lock().unwrap();
        match event {
            TextInputEvent::Enter { surface } => {
                let window_id = wayland::make_wid(&surface);
                text_input_data.surface = Some(surface);

                let mut window = match windows.get(&window_id) {
                    Some(window) => window.lock().unwrap(),
                    None => return,
                };

                if window.ime_allowed() {
                    text_input.enable_and_commit(window.ime_purpose());
                    state.events_sink.push_window_event(WindowEvent::Ime(Ime::Enabled), window_id);
                }

                window.text_input_entered(text_input);
            },
            TextInputEvent::Leave { surface } => {
                text_input_data.surface = None;
                text_input_data.pending_commit = None;
                text_input_data.pending_preedit = None;

                // Always issue a disable.
                text_input.disable_and_commit();

                let window_id = wayland::make_wid(&surface);

                // XXX this check is essential, because `leave` could have a
                // reference to nil surface...
                let mut window = match windows.get(&window_id) {
                    Some(window) => window.lock().unwrap(),
                    None => return,
                };

                window.text_input_left(text_input);

                state.events_sink.push_window_event(WindowEvent::Ime(Ime::Disabled), window_id);
            },
            TextInputEvent::PreeditString { text, cursor_begin, cursor_end } => {
                let text = text.unwrap_or_default();
                let cursor_begin = usize::try_from(cursor_begin)
                    .ok()
                    .and_then(|idx| text.is_char_boundary(idx).then_some(idx));
                let cursor_end = usize::try_from(cursor_end)
                    .ok()
                    .and_then(|idx| text.is_char_boundary(idx).then_some(idx));

                text_input_data.pending_preedit = Some(Preedit { text, cursor_begin, cursor_end })
            },
            TextInputEvent::CommitString { text } => {
                text_input_data.pending_preedit = None;
                text_input_data.pending_commit = text;
            },
            TextInputEvent::Done { serial } => {
                // The pending state ends with this `done`, even when it's not delivered.
                let pending_commit = text_input_data.pending_commit.take();
                let pending_preedit = text_input_data.pending_preedit.take();

                let window_id = match text_input_data.surface.as_ref() {
                    Some(surface) => wayland::make_wid(surface),
                    None => return,
                };

                // The compositor sent this before it handled our latest enable or disable, so the
                // text belongs to the input the user has already left.
                if !data.serials.lock().unwrap().is_current(serial) {
                    return;
                }

                // Clear preedit, unless all we'll be doing next is sending a new preedit.
                if pending_commit.is_some() || pending_preedit.is_none() {
                    state.events_sink.push_window_event(
                        WindowEvent::Ime(Ime::Preedit(String::new(), None)),
                        window_id,
                    );
                }

                // Send `Commit`.
                if let Some(text) = pending_commit {
                    state
                        .events_sink
                        .push_window_event(WindowEvent::Ime(Ime::Commit(text)), window_id);
                }

                // Send preedit.
                if let Some(preedit) = pending_preedit {
                    let cursor_range =
                        preedit.cursor_begin.map(|b| (b, preedit.cursor_end.unwrap_or(b)));

                    state.events_sink.push_window_event(
                        WindowEvent::Ime(Ime::Preedit(preedit.text, cursor_range)),
                        window_id,
                    );
                }
            },
            TextInputEvent::DeleteSurroundingText { .. } => {
                // Not handled.
            },
            _ => {},
        }
    }
}

pub trait ZwpTextInputV3Ext {
    fn set_content_type_by_purpose(&self, purpose: ImePurpose);

    /// Enable the text input and commit, starting a new input.
    fn enable_and_commit(&self, purpose: ImePurpose);

    /// Disable the text input and commit, ending the current input.
    fn disable_and_commit(&self);

    /// Commit an update of the current input.
    ///
    /// All commits must go through this trait, since the compositor refers to them by count.
    fn commit_update(&self);
}

impl ZwpTextInputV3Ext for ZwpTextInputV3 {
    fn set_content_type_by_purpose(&self, purpose: ImePurpose) {
        let (hint, purpose) = match purpose {
            ImePurpose::Normal => (ContentHint::None, ContentPurpose::Normal),
            ImePurpose::Password => (ContentHint::SensitiveData, ContentPurpose::Password),
            ImePurpose::Terminal => (ContentHint::None, ContentPurpose::Terminal),
        };
        self.set_content_type(hint, purpose);
    }

    fn enable_and_commit(&self, purpose: ImePurpose) {
        let mut serials = self.data::<TextInputData>().unwrap().serials.lock().unwrap();
        self.enable();
        self.set_content_type_by_purpose(purpose);
        self.commit();
        serials.enable();
    }

    fn disable_and_commit(&self) {
        let mut serials = self.data::<TextInputData>().unwrap().serials.lock().unwrap();
        self.disable();
        self.commit();
        serials.disable();
    }

    fn commit_update(&self) {
        let mut serials = self.data::<TextInputData>().unwrap().serials.lock().unwrap();
        self.commit();
        serials.update();
    }
}

/// The Data associated with the text input.
#[derive(Default)]
pub struct TextInputData {
    inner: std::sync::Mutex<TextInputDataInner>,

    /// Separate from `inner`, which is held while locking the window. This one is locked with the
    /// window already locked, so nothing else must be locked while holding it.
    serials: std::sync::Mutex<CommitSerials>,
}

/// Tracks which `done` events belong to the current input.
///
/// The serial of `done` is the number of commits the compositor has handled, wrapping around.
#[derive(Default)]
struct CommitSerials {
    /// The number of commits sent.
    sent: u32,

    /// The value of `sent` for the commit which enabled the text input, `None` when disabled.
    enabled_at: Option<u32>,
}

impl CommitSerials {
    fn update(&mut self) {
        self.sent = self.sent.wrapping_add(1);
    }

    fn enable(&mut self) {
        self.update();
        self.enabled_at = Some(self.sent);
    }

    fn disable(&mut self) {
        self.update();
        self.enabled_at = None;
    }

    /// Whether the text sent with `serial` should be delivered to the current input.
    ///
    /// That's the case unless the compositor is known to have sent it before handling the latest
    /// enable. The serial could be behind `sent`, since updates like the cursor area don't
    /// invalidate the text.
    ///
    /// Zero doesn't tell which input the text is for. Smithay sends it instead of the actual serial
    /// when the input method lags behind, which a cursor area update is enough for. Deliver such
    /// text, since dropping it loses valid input, even though it could be for the previous input
    /// when IME was just enabled again. The same goes for an actual zero after wrapping around.
    fn is_current(&self, serial: u32) -> bool {
        self.enabled_at
            .is_some_and(|enabled_at| serial == 0 || serial.wrapping_sub(enabled_at) as i32 >= 0)
    }
}

#[derive(Default)]
pub struct TextInputDataInner {
    /// The `WlSurface` we're performing input to.
    surface: Option<WlSurface>,

    /// The commit to submit on `done`.
    pending_commit: Option<String>,

    /// The preedit to submit on `done`.
    pending_preedit: Option<Preedit>,
}

/// The state of the preedit.
struct Preedit {
    text: String,
    cursor_begin: Option<usize>,
    cursor_end: Option<usize>,
}

delegate_dispatch!(WinitState: [ZwpTextInputManagerV3: GlobalData] => TextInputState);
delegate_dispatch!(WinitState: [ZwpTextInputV3: TextInputData] => TextInputState);

#[cfg(test)]
mod tests {
    use super::CommitSerials;

    #[test]
    fn done_sent_before_reenable_is_stale() {
        let mut serials = CommitSerials::default();
        assert!(!serials.is_current(0));
        serials.enable();
        assert!(serials.is_current(1));

        serials.disable();
        assert!(!serials.is_current(1));
        assert!(!serials.is_current(2));

        serials.enable();
        assert!(!serials.is_current(1));
        assert!(!serials.is_current(2));
        assert!(serials.is_current(3));
    }

    #[test]
    fn done_stays_current_across_updates() {
        let mut serials = CommitSerials::default();
        serials.enable();
        serials.update();
        serials.update();
        assert!(serials.is_current(1));
        assert!(serials.is_current(2));
        assert!(serials.is_current(3));
    }

    #[test]
    fn done_with_unknown_serial_is_current_while_enabled() {
        let mut serials = CommitSerials::default();
        assert!(!serials.is_current(0));
        serials.enable();
        serials.update();
        assert!(serials.is_current(0));

        serials.disable();
        assert!(!serials.is_current(0));

        serials.enable();
        assert!(serials.is_current(0));
        assert!(!serials.is_current(1));
    }

    #[test]
    fn serials_wrap_around() {
        let mut serials = CommitSerials { sent: u32::MAX - 2, enabled_at: None };
        serials.enable();
        serials.update();
        serials.update();
        assert_eq!(serials.sent, 0);
        assert!(!serials.is_current(u32::MAX - 2));
        assert!(serials.is_current(u32::MAX - 1));
        assert!(serials.is_current(u32::MAX));
        assert!(serials.is_current(0));

        serials.disable();
        assert!(!serials.is_current(0));
        serials.enable();
        assert!(serials.is_current(0));
        assert!(!serials.is_current(u32::MAX));
        assert!(!serials.is_current(1));
        assert!(serials.is_current(2));
    }
}
