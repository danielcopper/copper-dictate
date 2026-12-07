use std::cell::Cell;
use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::rc::Rc;
use std::time::{Duration, Instant};

use reis::Interface;
use reis::PendingRequestResult;
use reis::ei::{self, connection::DisconnectReason, handshake::ContextType, keyboard::KeyState};
use reis::event::{self, DeviceCapability, EiEvent, EiEventConverter};
use reis::handshake::{EiHandshaker, HandshakeError, HandshakeResp};
use rustix::event::{PollFd, PollFlags};
use rustix::time::{ClockId, clock_gettime};
use thiserror::Error;

use crate::platform;
use crate::platform::remote_desktop::RemoteDesktop;

const KEY_LEFTSHIFT: u32 = 42;
const KEY_INSERT: u32 = 110;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub(crate) enum KeyboardError {
    #[error("the input emulation socket failed: {0}")]
    Io(#[from] io::Error),
    #[error("the input emulation failed: {0}")]
    Protocol(#[from] reis::Error),
    #[error("the input emulation failed: {0}")]
    Event(#[from] event::EventError),
    #[error("the input emulation's message is not understood: {0}")]
    Parse(String),
    /// Traced in the portal's source, not checked on a device: a restart of the portal arrives
    /// this way.
    #[error("the compositor ended the remote control session on purpose ({})", .0.as_deref().unwrap_or("no reason given"))]
    EndedOnPurpose(Option<String>),
    #[error("the compositor ended the input emulation ({})", .0.as_deref().unwrap_or("no reason given"))]
    Disconnected(Option<String>),
    #[error("the compositor did not set the input emulation up within {} s", CONNECT_TIMEOUT.as_secs())]
    NoAnswer,
    #[error("the compositor offers no emulated keyboard")]
    NoKeyboard,
    #[error("the compositor has paused the emulated keyboard")]
    Paused,
}

impl KeyboardError {
    /// Whether the input emulation is gone, so that only a new session brings it back.
    pub(crate) fn ends_the_session(&self) -> bool {
        !matches!(self, Self::NoKeyboard | Self::Paused)
    }
}

/// `portal` is what the input emulation lasts as long as.
pub(crate) struct Keyboard<P = zbus::Connection> {
    context: ei::Context,
    connection: event::Connection,
    converter: EiEventConverter,
    device: Option<event::Device>,
    resumed: bool,
    /// The modifier keys the whole seat holds down, as an xkb mask, which `KWin` reports.
    depressed: u32,
    synced: Rc<Cell<bool>>,
    sequence: u32,
    _portal: P,
}

impl Keyboard {
    /// Sets the input emulation up and waits for its keyboard, both within a few seconds.
    pub(crate) fn connect(session: RemoteDesktop) -> Result<Self, KeyboardError> {
        let (portal, eis) = session.into_parts();
        Self::over(UnixStream::from(eis), portal)
    }
}

impl<P> Keyboard<P> {
    fn over(socket: UnixStream, portal: P) -> Result<Self, KeyboardError> {
        let context = ei::Context::new(socket)?;
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let handshake = handshake(&context, deadline)?;
        let converter = EiEventConverter::new(&context, handshake);
        let mut keyboard = Self {
            connection: converter.connection().clone(),
            context,
            converter,
            device: None,
            resumed: false,
            depressed: 0,
            synced: Rc::new(Cell::new(true)),
            sequence: 0,
            _portal: portal,
        };
        keyboard.handle_what_was_read()?;
        while !keyboard.resumed {
            if Instant::now() >= deadline {
                return Err(if keyboard.device.is_some() {
                    KeyboardError::Paused
                } else {
                    KeyboardError::NoKeyboard
                });
            }
            if platform::poll_until(
                &mut [PollFd::new(&keyboard.context, PollFlags::IN)],
                Some(deadline),
            )? {
                keyboard.dispatch()?;
            }
        }
        Ok(keyboard)
    }

    pub(crate) fn fd(&self) -> BorrowedFd<'_> {
        self.context.as_fd()
    }

    /// Handles what the compositor sent; call it when the socket is readable.
    pub(crate) fn dispatch(&mut self) -> Result<(), KeyboardError> {
        read(&self.context)?;
        self.handle_what_was_read()
    }

    /// The handshake's read may already hold what follows it, such as the compositor's seat.
    fn handle_what_was_read(&mut self) -> Result<(), KeyboardError> {
        while let Some(result) = self.context.pending_event() {
            match result {
                PendingRequestResult::Request(event) => self.converter.handle_event(event)?,
                PendingRequestResult::ParseError(error) => {
                    return Err(KeyboardError::Parse(error.to_string()));
                }
                PendingRequestResult::InvalidObject(_) => {}
            }
        }
        while let Some(event) = self.converter.next_event() {
            self.handle(event)?;
        }
        self.flush()
    }

    /// Asks the compositor to answer once it has handled everything before, so that what it sent
    /// before the answer, such as the modifier keys held, has arrived by [`Self::synced`].
    pub(crate) fn request_sync(&mut self) -> Result<(), KeyboardError> {
        let synced = Rc::new(Cell::new(false));
        let callback = self.connection.connection().sync(ei::Callback::VERSION);
        self.converter.add_callback_handler(callback, {
            let synced = Rc::clone(&synced);
            move |_| synced.set(true)
        });
        self.synced = synced;
        self.flush()
    }

    pub(crate) fn synced(&self) -> bool {
        self.synced.get()
    }

    /// Whether the seat holds a modifier key down. A lock turned on, such as Caps Lock, does not
    /// count.
    pub(crate) fn modifiers_held(&self) -> bool {
        self.depressed != 0
    }

    /// Presses and releases Shift+Insert, which pastes whatever the keyboard layout.
    pub(crate) fn paste(&mut self) -> Result<(), KeyboardError> {
        let device = self.device.as_ref().ok_or(KeyboardError::NoKeyboard)?;
        if !self.resumed {
            return Err(KeyboardError::Paused);
        }
        let keyboard: ei::Keyboard = device.interface().ok_or(KeyboardError::NoKeyboard)?;
        let serial = self.connection.serial();
        device.device().start_emulating(serial, self.sequence);
        self.sequence = self.sequence.wrapping_add(1);
        for (key, state) in [
            (KEY_LEFTSHIFT, KeyState::Press),
            (KEY_INSERT, KeyState::Press),
            (KEY_INSERT, KeyState::Released),
            (KEY_LEFTSHIFT, KeyState::Released),
        ] {
            keyboard.key(key, state);
            device.device().frame(serial, now_in_microseconds());
        }
        device.device().stop_emulating(serial);
        self.flush()
    }

    fn handle(&mut self, event: EiEvent) -> Result<(), KeyboardError> {
        match event {
            EiEvent::SeatAdded(added) => {
                added
                    .seat
                    .bind_capabilities(DeviceCapability::Keyboard.into());
            }
            EiEvent::DeviceAdded(added)
                if added.device.has_capability(DeviceCapability::Keyboard) =>
            {
                self.device = Some(added.device);
                self.resumed = false;
                self.depressed = 0;
            }
            EiEvent::DeviceResumed(resumed) if self.device.as_ref() == Some(&resumed.device) => {
                self.resumed = true;
            }
            EiEvent::DevicePaused(paused) if self.device.as_ref() == Some(&paused.device) => {
                self.resumed = false;
                self.depressed = 0;
            }
            EiEvent::DeviceRemoved(removed) if self.device.as_ref() == Some(&removed.device) => {
                self.device = None;
                self.resumed = false;
                self.depressed = 0;
            }
            EiEvent::KeyboardModifiers(modifiers)
                if self.device.as_ref() == Some(&modifiers.device) =>
            {
                self.depressed = modifiers.depressed;
            }
            EiEvent::Disconnected(disconnected) => return Err(lost(disconnected)),
            _ => {}
        }
        Ok(())
    }

    fn flush(&self) -> Result<(), KeyboardError> {
        match self.connection.flush() {
            Err(error) if error != rustix::io::Errno::AGAIN => Err(io::Error::from(error).into()),
            _ => Ok(()),
        }
    }
}

/// The handshake `reis` does blocking, with a deadline, so a silent compositor cannot hold
/// the insertion up.
fn handshake(context: &ei::Context, deadline: Instant) -> Result<HandshakeResp, KeyboardError> {
    let mut handshaker = EiHandshaker::new("copper-dictate", ContextType::Sender);
    loop {
        if Instant::now() >= deadline {
            return Err(KeyboardError::NoAnswer);
        }
        if !platform::poll_until(&mut [PollFd::new(context, PollFlags::IN)], Some(deadline))? {
            continue;
        }
        read(context)?;
        while let Some(result) = context.pending_event() {
            let event = match result {
                PendingRequestResult::Request(event) => event,
                PendingRequestResult::ParseError(error) => {
                    return Err(KeyboardError::Parse(error.to_string()));
                }
                PendingRequestResult::InvalidObject(id) => {
                    return Err(reis::Error::from(HandshakeError::InvalidObject(id)).into());
                }
            };
            if let Some(response) = handshaker.handle_event(event).map_err(reis::Error::from)? {
                return Ok(response);
            }
        }
    }
}

/// A disconnect on purpose is an end on purpose; any other reason is a failure.
fn lost(disconnected: event::Disconnected) -> KeyboardError {
    match disconnected.reason {
        DisconnectReason::Disconnected => KeyboardError::EndedOnPurpose(disconnected.explanation),
        _ => KeyboardError::Disconnected(disconnected.explanation),
    }
}

fn read(context: &ei::Context) -> Result<(), KeyboardError> {
    match context.read() {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
            Err(KeyboardError::Disconnected(None))
        }
        Err(error) => Err(error.into()),
    }
}

fn now_in_microseconds() -> u64 {
    let now = clock_gettime(ClockId::Monotonic);
    let seconds = u64::try_from(now.tv_sec).unwrap_or_default();
    let micros = u64::try_from(now.tv_nsec / 1000).unwrap_or_default();
    seconds * 1_000_000 + micros
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::thread;

    use reis::PendingRequestResult;
    use reis::ei::connection::DisconnectReason;
    use reis::eis::{self, device::DeviceType};
    use reis::event::{DeviceCapability, Disconnected};
    use reis::handshake::{EisHandshakeResp, EisHandshaker};
    use reis::request::{EisRequest, EisRequestConverter};
    use rustix::event::{PollFd, PollFlags};

    use super::{Keyboard, KeyboardError, lost};

    /// Mod4, where xkb's usual keymaps put Meta.
    const META: u32 = 1 << 6;
    /// Lock, Caps Lock's modifier.
    const CAPS_LOCK: u32 = 1 << 1;

    fn next_request(context: &eis::Context) -> eis::Request {
        loop {
            if let Some(result) = context.pending_request() {
                let PendingRequestResult::Request(request) = result else {
                    panic!("the client sent a request the compositor does not understand");
                };
                return request;
            }
            rustix::event::poll(&mut [PollFd::new(context, PollFlags::IN)], None).unwrap();
            context.read().unwrap();
        }
    }

    fn handshake(context: &eis::Context) -> EisHandshakeResp {
        let mut handshaker = EisHandshaker::new(context, 1);
        loop {
            if let Some(response) = handshaker.handle_request(next_request(context)).unwrap() {
                return response;
            }
        }
    }

    enum Step {
        Modifiers {
            depressed: u32,
            locked: u32,
        },
        Pause,
        Remove,
        /// Holds the client's next sync request back until `AnswerSync`.
        AwaitSync,
        AnswerSync,
    }

    fn held(depressed: u32) -> Step {
        Step::Modifiers {
            depressed,
            locked: 0,
        }
    }

    /// Adds its seat right after the handshake, so the client reads the handshake's answer and
    /// the seat at once; the keyboard follows the client's bind, and then the steps.
    fn compositor(socket: UnixStream, steps: Vec<Step>) {
        let context = eis::Context::new(socket).unwrap();
        let mut converter = EisRequestConverter::new(&context, handshake(&context), 1);
        let seat = converter
            .handle()
            .add_seat(Some("seat"), DeviceCapability::Keyboard.into());
        context.flush().unwrap();
        let device = loop {
            converter.handle_request(next_request(&context)).unwrap();
            if let Some(EisRequest::Bind(_)) = converter.next_request() {
                let device = seat.add_device(
                    Some("keyboard"),
                    DeviceType::Virtual,
                    DeviceCapability::Keyboard.into(),
                    |_| {},
                );
                device.resumed();
                context.flush().unwrap();
                break device;
            }
        };
        let keyboard: eis::Keyboard = device.interface().unwrap();
        let mut sync = None;
        for step in steps {
            match step {
                Step::Modifiers { depressed, locked } => {
                    converter.handle().with_next_serial(|serial| {
                        keyboard.modifiers(serial, depressed, locked, 0, 0);
                    });
                }
                Step::Pause => device.paused(),
                Step::Remove => device.remove(),
                Step::AwaitSync => loop {
                    let request = next_request(&context);
                    if matches!(
                        request,
                        eis::Request::Connection(_, eis::connection::Request::Sync { .. })
                    ) {
                        sync = Some(request);
                        break;
                    }
                    converter.handle_request(request).unwrap();
                },
                Step::AnswerSync => converter.handle_request(sync.take().unwrap()).unwrap(),
            }
            context.flush().unwrap();
        }
    }

    fn connected(steps: Vec<Step>) -> (Keyboard<()>, thread::JoinHandle<()>) {
        let (client, server) = UnixStream::pair().unwrap();
        let compositor = thread::spawn(move || compositor(server, steps));
        (Keyboard::over(client, ()).unwrap(), compositor)
    }

    fn synced(keyboard: &mut Keyboard<()>) {
        keyboard.request_sync().unwrap();
        while !keyboard.synced() {
            rustix::event::poll(&mut [PollFd::new(&keyboard.fd(), PollFlags::IN)], None).unwrap();
            keyboard.dispatch().unwrap();
        }
    }

    #[test]
    fn a_seat_that_arrives_with_the_handshakes_answer_brings_the_keyboard() {
        let (client, server) = UnixStream::pair().unwrap();
        let compositor = thread::spawn(move || compositor(server, Vec::new()));
        let keyboard = Keyboard::over(client, ());
        assert!(keyboard.is_ok(), "{:?}", keyboard.err());
        compositor.join().unwrap();
    }

    #[test]
    fn a_modifier_the_compositor_reports_held_counts_until_it_reports_it_released() {
        let (mut keyboard, compositor) = connected(vec![
            Step::AwaitSync,
            held(META),
            Step::AnswerSync,
            Step::AwaitSync,
            held(0),
            Step::AnswerSync,
        ]);

        synced(&mut keyboard);
        let while_held = keyboard.modifiers_held();
        synced(&mut keyboard);

        assert!(while_held);
        assert!(!keyboard.modifiers_held());
        compositor.join().unwrap();
    }

    #[test]
    fn caps_lock_turned_on_holds_no_modifier() {
        let (mut keyboard, compositor) = connected(vec![
            Step::AwaitSync,
            Step::Modifiers {
                depressed: 0,
                locked: CAPS_LOCK,
            },
            Step::AnswerSync,
        ]);

        synced(&mut keyboard);

        assert!(!keyboard.modifiers_held());
        compositor.join().unwrap();
    }

    #[test]
    fn a_paused_keyboard_forgets_the_modifiers_held_before() {
        let (mut keyboard, compositor) = connected(vec![
            Step::AwaitSync,
            held(META),
            Step::AnswerSync,
            Step::AwaitSync,
            Step::Pause,
            Step::AnswerSync,
        ]);

        synced(&mut keyboard);
        let before_the_pause = keyboard.modifiers_held();
        synced(&mut keyboard);

        assert!(before_the_pause);
        assert!(!keyboard.modifiers_held());
        compositor.join().unwrap();
    }

    #[test]
    fn a_removed_keyboard_forgets_the_modifiers_held_before() {
        let (mut keyboard, compositor) = connected(vec![
            Step::AwaitSync,
            held(META),
            Step::AnswerSync,
            Step::AwaitSync,
            Step::Remove,
            Step::AnswerSync,
        ]);

        synced(&mut keyboard);
        let before_the_removal = keyboard.modifiers_held();
        synced(&mut keyboard);

        assert!(before_the_removal);
        assert!(!keyboard.modifiers_held());
        compositor.join().unwrap();
    }

    fn disconnected(reason: DisconnectReason) -> Disconnected {
        Disconnected {
            last_serial: 0,
            reason,
            explanation: Some("why".to_owned()),
        }
    }

    #[test]
    fn a_disconnect_on_purpose_is_an_end_on_purpose_and_any_other_is_a_failure() {
        assert!(matches!(
            lost(disconnected(DisconnectReason::Disconnected)),
            KeyboardError::EndedOnPurpose(Some(why)) if why == "why"
        ));
        for reason in [
            DisconnectReason::Error,
            DisconnectReason::Mode,
            DisconnectReason::Protocol,
            DisconnectReason::Value,
            DisconnectReason::Transport,
        ] {
            assert!(
                matches!(
                    lost(disconnected(reason)),
                    KeyboardError::Disconnected(Some(_))
                ),
                "{reason:?}"
            );
        }
    }
}
