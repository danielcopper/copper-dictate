mod motion;
mod paint;
mod scene;
mod text;

use std::io;
use std::os::fd::AsFd;
use std::time::Instant;

use rustix::event::{PollFd, PollFlags};
use smithay_client_toolkit::compositor::{
    CompositorHandler, CompositorState, FrameCallbackData, Region,
};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};
use wayland_client::backend::WaylandError;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_shm, wl_surface};
use wayland_client::{Connection, EventQueue, QueueHandle};

use self::paint::{Canvas, Mask, Painter, ROOM_BESIDE, SURFACE_HEIGHT};
use self::scene::{GAP, PADDING, PADDING_BESIDE_TEXT, Run, Scene, WAVE_WIDTH};
use self::text::Fonts;
use crate::daemon::protocol::{ReadError, read_message};
use crate::log;
use crate::platform;
use crate::session::OverlayEvent;
use crate::xdg::Env;

/// A line of the daemon's longer than this is no event; it is dropped.
const LONGEST_LINE: usize = 64 * 1024;
/// The room the label's overshoot may take beyond its widest text.
const OVERSHOOT_ROOM: f64 = 1.1;

/// Runs the overlay until the daemon's events end, and says whether it ended without an error.
pub(crate) fn run(env: Env<'_>) -> bool {
    let fonts = match Fonts::load(env) {
        Ok(fonts) => Some(fonts),
        Err(error) => {
            log::eprint(format_args!("the overlay shows no text: {error}"));
            None
        }
    };
    match serve(fonts) {
        Ok(()) => true,
        Err(error) => {
            log::eprint(format_args!("the overlay stops: {error}"));
            false
        }
    }
}

fn serve(fonts: Option<Fonts>) -> Result<(), String> {
    let connection = Connection::connect_to_env()
        .map_err(|error| format!("no Wayland compositor answers: {error}"))?;
    let (globals, mut queue): (_, EventQueue<Overlay>) =
        registry_queue_init(&connection).map_err(wayland)?;
    let handle = queue.handle();
    let compositor = CompositorState::bind(&globals, &handle)
        .map_err(|error| format!("the compositor offers no wl_compositor: {error}"))?;
    let layer_shell = LayerShell::bind(&globals, &handle)
        .map_err(|error| format!("the compositor offers no layer shell: {error}"))?;
    let shm = Shm::bind(&globals, &handle)
        .map_err(|error| format!("the compositor offers no wl_shm: {error}"))?;
    let pool = SlotPool::new(64 * 1024, &shm).map_err(wayland)?;
    let mut overlay = Overlay {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &handle),
        compositor,
        layer_shell,
        shm,
        pool,
        scene: Scene::new(Instant::now()),
        painter: Painter::default(),
        fonts,
        width: 0,
        surface: None,
        failure: None,
    };
    overlay.width = overlay.surface_width();
    let stdin = io::stdin();
    let mut lines = Lines::default();
    let mut read = vec![0; 16 * 1024];
    loop {
        queue.dispatch_pending(&mut overlay).map_err(wayland)?;
        if let Some(failure) = overlay.failure.take() {
            return Err(failure);
        }
        queue.flush().map_err(wayland)?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let compositor_fd = guard.connection_fd();
        let mut waiting = [
            PollFd::new(&compositor_fd, PollFlags::IN),
            PollFd::new(&stdin, PollFlags::IN),
        ];
        platform::poll_until(&mut waiting, None).map_err(wayland)?;
        let compositor_spoke = !waiting[0].revents().is_empty();
        let daemon_spoke = !waiting[1].revents().is_empty();
        if compositor_spoke {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(wayland(error)),
            }
        } else {
            drop(guard);
        }
        if daemon_spoke {
            let length = match rustix::io::read(stdin.as_fd(), &mut read) {
                Ok(0) => return Ok(()),
                Ok(length) => length,
                Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => continue,
                Err(error) => return Err(format!("cannot read the daemon's events: {error}")),
            };
            for event in lines.push(&read[..length]) {
                match event {
                    Ok(event) => overlay.apply(event, &handle),
                    Err(error) => log::eprint(format_args!(
                        "the overlay skips a line that is no event: {error}"
                    )),
                }
            }
        }
    }
}

fn wayland(error: impl std::fmt::Display) -> String {
    format!("the Wayland connection failed: {error}")
}

/// The daemon's events as they arrive in pieces, one JSON message a line.
#[derive(Default)]
struct Lines {
    pending: Vec<u8>,
}

impl Lines {
    fn push(&mut self, bytes: &[u8]) -> Vec<Result<OverlayEvent, ReadError>> {
        self.pending.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            match read_message::<OverlayEvent>(&mut line.as_slice()) {
                Ok(Some(event)) => events.push(Ok(event)),
                Ok(None) => {}
                Err(error) => events.push(Err(error)),
            }
        }
        if self.pending.len() > LONGEST_LINE {
            self.pending.clear();
        }
        events
    }
}

struct Surface {
    layer: LayerSurface,
    scale: u32,
    configured: bool,
    /// The label's text as last drawn, at the scale it was drawn at.
    mask: Option<(Vec<Run>, u32, Mask)>,
}

struct Overlay {
    registry: RegistryState,
    outputs: OutputState,
    compositor: CompositorState,
    layer_shell: LayerShell,
    shm: Shm,
    pool: SlotPool,
    scene: Scene,
    painter: Painter,
    fonts: Option<Fonts>,
    /// The surface's width in logical pixels, room for the widest pill and its shadow.
    width: u32,
    surface: Option<Surface>,
    failure: Option<String>,
}

impl Overlay {
    fn surface_width(&mut self) -> u32 {
        let widest = self.fonts.as_mut().map_or(0.0, |fonts| {
            scene::widest_labels(Instant::now())
                .iter()
                .map(|runs| fonts.width(runs))
                .fold(0.0, f64::max)
        });
        let pill = PADDING + WAVE_WIDTH + GAP + widest + PADDING_BESIDE_TEXT;
        logical(pill * OVERSHOOT_ROOM + 2.0 * ROOM_BESIDE)
    }

    fn apply(&mut self, event: OverlayEvent, handle: &QueueHandle<Self>) {
        let fonts = &mut self.fonts;
        self.scene.apply(event, Instant::now(), &mut |runs| {
            fonts.as_mut().map_or(0.0, |fonts| fonts.width(runs))
        });
        if self.scene.shown() && self.surface.is_none() {
            self.surface = self.create_surface(handle);
        }
    }

    /// A surface on the screen the compositor picks, the active one; it takes no input.
    fn create_surface(&mut self, handle: &QueueHandle<Self>) -> Option<Surface> {
        let surface = self.compositor.create_surface(handle);
        match Region::new(&self.compositor) {
            Ok(nothing) => surface.set_input_region(Some(nothing.wl_region())),
            Err(error) => {
                self.failure = Some(format!(
                    "cannot make the overlay let clicks through: {error}"
                ));
                return None;
            }
        }
        let layer = self.layer_shell.create_layer_surface(
            handle,
            surface,
            Layer::Overlay,
            Some("copper-dictate"),
            None,
        );
        layer.set_anchor(Anchor::BOTTOM);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_exclusive_zone(0);
        layer.set_size(self.width, logical(SURFACE_HEIGHT));
        layer.commit();
        Some(Surface {
            layer,
            scale: 1,
            configured: false,
            mask: None,
        })
    }

    fn draw(&mut self, handle: &QueueHandle<Self>) {
        let now = Instant::now();
        if !self.scene.shown() && self.scene.gone(now) {
            self.surface = None;
            return;
        }
        let Some(surface) = &mut self.surface else {
            return;
        };
        if !surface.configured {
            return;
        }
        let fonts = &mut self.fonts;
        let look = self.scene.look(now, &mut |runs| {
            fonts.as_mut().map_or(0.0, |fonts| fonts.width(runs))
        });
        let scale = surface.scale;
        let label = look.label.as_ref().map(|label| label.runs.clone());
        let redraw_text = match (&surface.mask, &label) {
            (Some((drawn, drawn_scale, _)), Some(wanted)) => {
                drawn != wanted || *drawn_scale != scale
            }
            (None, Some(_)) => true,
            (_, None) => false,
        };
        if redraw_text && let (Some(wanted), Some(fonts)) = (label, self.fonts.as_mut()) {
            let mask = fonts.mask(&wanted, scale);
            surface.mask = Some((wanted, scale, mask));
        }
        let width = self.width * scale;
        let height = logical(SURFACE_HEIGHT) * scale;
        let (Ok(buffer_width), Ok(buffer_height), Ok(stride)) = (
            i32::try_from(width),
            i32::try_from(height),
            i32::try_from(width * 4),
        ) else {
            return;
        };
        let (buffer, pixels) = match self.pool.create_buffer(
            buffer_width,
            buffer_height,
            stride,
            wl_shm::Format::Argb8888,
        ) {
            Ok(created) => created,
            Err(error) => {
                self.failure = Some(format!("cannot make the overlay's buffer: {error}"));
                return;
            }
        };
        self.painter.paint(
            &look,
            surface.mask.as_ref().map(|(_, _, mask)| mask),
            &mut Canvas {
                width,
                height,
                scale,
                pixels,
            },
        );
        let wl_surface = surface.layer.wl_surface();
        wl_surface.damage_buffer(0, 0, buffer_width, buffer_height);
        wl_surface.frame(handle, FrameCallbackData(wl_surface.clone()));
        if let Err(error) = buffer.attach_to(wl_surface) {
            self.failure = Some(format!("cannot show the overlay's buffer: {error}"));
            return;
        }
        surface.layer.commit();
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "surface sizes are a few hundred pixels"
)]
fn logical(size: f64) -> u32 {
    size.ceil().max(1.0) as u32
}

impl CompositorHandler for Overlay {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        changed: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if let Some(surface) = &mut self.surface
            && surface.layer.wl_surface() == changed
            && let Ok(scale) = u32::try_from(factor.max(1))
        {
            surface.scale = scale;
            changed.set_buffer_scale(factor.max(1));
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _: &Connection,
        handle: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.draw(handle);
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for Overlay {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for Overlay {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface) {
        if self
            .surface
            .as_ref()
            .is_some_and(|surface| surface.layer == *layer)
        {
            self.surface = None;
        }
    }

    fn configure(
        &mut self,
        _: &Connection,
        handle: &QueueHandle<Self>,
        layer: &LayerSurface,
        _: LayerSurfaceConfigure,
        _: u32,
    ) {
        let Some(surface) = &mut self.surface else {
            return;
        };
        if surface.layer != *layer || surface.configured {
            return;
        }
        surface.configured = true;
        self.draw(handle);
    }
}

impl ShmHandler for Overlay {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Overlay {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }

    registry_handlers![OutputState];
}

delegate_registry!(Overlay);
delegate_dispatch2!(Overlay);

#[cfg(test)]
mod tests {
    use super::{LONGEST_LINE, Lines};
    use crate::session::OverlayEvent;

    #[test]
    fn events_arrive_whole_however_the_lines_are_cut() {
        let mut lines = Lines::default();

        let first = lines.push(b"{\"event\":\"recording\"}\n{\"event\":\"lev");
        let rest = lines.push(b"el\",\"dbfs\":-20.5}\n{\"event\":\"done\"}\n");

        assert!(
            matches!(first[..], [Ok(OverlayEvent::Recording)]),
            "{first:?}"
        );
        assert_eq!(
            rest.into_iter().map(Result::ok).collect::<Vec<_>>(),
            [
                Some(OverlayEvent::Level { dbfs: -20.5 }),
                Some(OverlayEvent::Done)
            ]
        );
    }

    #[test]
    fn a_line_that_is_no_event_is_an_error_and_the_next_line_still_counts() {
        let mut lines = Lines::default();

        let read = lines.push(b"{\"event\":\"dance\"}\n{\"event\":\"failed\"}\n");

        assert!(
            matches!(read[..], [Err(_), Ok(OverlayEvent::Failed)]),
            "{read:?}"
        );
    }

    #[test]
    fn a_line_without_an_end_is_dropped_once_it_grows_too_long() {
        let mut lines = Lines::default();
        lines.push(&vec![b'x'; LONGEST_LINE + 1]);

        let read = lines.push(b"{\"event\":\"done\"}\n");

        assert!(matches!(read[..], [Ok(OverlayEvent::Done)]), "{read:?}");
    }
}
