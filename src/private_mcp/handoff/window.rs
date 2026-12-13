use super::{
    super::{activate, button, motion, X11Display, SIZE, TIMEOUT},
    overlay::{self, Overlay},
    tray::{self, Action},
    Control, Display, Frame,
};
use anyhow::{anyhow, Result};
use std::{collections::BTreeSet, sync::Arc, time::Instant};
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition},
    event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, EventLoop},
    platform::{scancode::PhysicalKeyExtScancode, wayland::EventLoopBuilderExtWayland},
    window::{CursorIcon, Window, WindowId},
};
use x11rb::protocol::{
    xproto::{ConnectionExt as _, KEY_PRESS_EVENT, KEY_RELEASE_EVENT},
    xtest::ConnectionExt as _,
};

type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;
const FADE_SECONDS: f32 = 0.16;
const WIDTH: usize = SIZE.0 as usize;
const HEIGHT: usize = SIZE.1 as usize;

pub(super) fn run(
    frame: Frame,
    display: Display,
    control: Control,
    title: String,
    runtime: tokio::runtime::Handle,
) -> Result<()> {
    let event_loop = EventLoop::<Action>::with_user_event()
        .with_wayland()
        .with_any_thread(true)
        .build()?;
    let (visible, changes) = tokio::sync::watch::channel(false);
    runtime.spawn(tray::run(event_loop.create_proxy(), title.clone(), changes));
    let mut app = App::new(title, visible, frame, display, control)?;
    event_loop.run_app(&mut app)?;
    app.error.map_or(Ok(()), Err)
}

struct App {
    title: String,
    visible: tokio::sync::watch::Sender<bool>,
    tray_available: bool,
    frame: Frame,
    display: Display,
    control: Control,
    overlay: Overlay,
    view: Option<(Arc<Window>, Surface)>,
    input: Input,
    fade: Instant,
    opacity: f32,
    surface_pixels: Vec<u32>,
    error: Option<anyhow::Error>,
}

#[derive(Default)]
struct Input {
    pointer: Option<(i16, i16)>,
    lost_focus: bool,
    armed: bool,
    keys: BTreeSet<u8>,
    buttons: BTreeSet<u8>,
    scroll: f64,
}

fn key(d: &X11Display, code: u8, pressed: bool) -> Result<()> {
    d.conn()
        .xtest_fake_input(
            if pressed {
                KEY_PRESS_EVENT
            } else {
                KEY_RELEASE_EVENT
            },
            code,
            0,
            d.root(),
            0,
            0,
            0,
        )?
        .check()?;
    Ok(())
}

impl Input {
    fn keyboard(
        &mut self,
        display: &Display,
        control: &Control,
        code: u8,
        down: bool,
    ) -> Result<()> {
        if !control.human() || (!down && !self.keys.remove(&code)) {
            return Ok(());
        }
        let d = display.blocking_lock();
        d.extend_deadline(TIMEOUT);
        key(&d, code, down)?;
        if down {
            self.keys.insert(code);
        }
        Ok(())
    }
    fn over(&self) -> bool {
        self.pointer.is_some_and(|(x, y)| overlay::hit(x, y))
    }
    fn visible(&self, human: bool) -> bool {
        human || (self.pointer.is_some() && !self.lost_focus)
    }
    fn release(&mut self, d: &X11Display) -> Result<()> {
        for code in std::mem::take(&mut self.buttons) {
            button(d, code, false)?;
        }
        for code in std::mem::take(&mut self.keys) {
            key(d, code, false)?;
        }
        self.scroll = 0.;
        Ok(())
    }
    // Capture a whole press/release pair, including drags off the button.
    fn mouse(&mut self, display: &Display, control: &Control, code: u8, down: bool) -> Result<()> {
        let human = control.human();
        if self.armed {
            if code == 1 && !down {
                self.armed = false;
                if self.over() {
                    let d = display.blocking_lock();
                    d.extend_deadline(TIMEOUT);
                    self.release(&d)?;
                    control.set(!human);
                }
            }
            return Ok(());
        }
        if down && self.over() && self.visible(human) && self.buttons.is_empty() {
            self.armed = code == 1;
            return Ok(());
        }
        if !human {
            return Ok(());
        }
        let d = display.blocking_lock();
        d.extend_deadline(TIMEOUT);
        if down {
            let Some((x, y)) = self.pointer else {
                return Ok(());
            };
            motion(&d, x, y)?;
            if code == 1 {
                let id = d.conn().query_pointer(d.root())?.reply()?.child;
                if id != 0 && super::super::visible(&d, id)? {
                    activate(&d, id)?;
                }
            }
            button(&d, code, true)?;
            self.buttons.insert(code);
        } else if self.buttons.remove(&code) {
            button(&d, code, false)?;
        }
        Ok(())
    }
}

impl App {
    fn new(
        title: String,
        visible: tokio::sync::watch::Sender<bool>,
        frame: Frame,
        display: Display,
        control: Control,
    ) -> Result<Self> {
        Ok(Self {
            title,
            visible,
            tray_available: true,
            frame,
            display,
            control,
            overlay: Overlay::new()?,
            view: None,
            input: Input::default(),
            fade: Instant::now(),
            opacity: 0.,
            surface_pixels: vec![0; WIDTH * HEIGHT],
            error: None,
        })
    }

    fn init(&mut self, el: &ActiveEventLoop) -> Result<()> {
        let window = Arc::new(
            el.create_window(
                Window::default_attributes()
                    .with_title(&self.title)
                    .with_resizable(false)
                    .with_inner_size(LogicalSize::new(WIDTH as u32, HEIGHT as u32)),
            )?,
        );
        let context = softbuffer::Context::new(window.clone()).map_err(|e| anyhow!("{e}"))?;
        let surface = Surface::new(&context, window.clone()).map_err(|e| anyhow!("{e}"))?;
        self.frame.lock().unwrap().window = Arc::downgrade(&window);
        window.request_redraw();
        self.view = Some((window, surface));
        self.visible.send_replace(true);
        Ok(())
    }

    fn hide(&mut self) -> Result<()> {
        // Drop only the host surface. Xwayland keeps feeding the last frame
        // to the bridge while hidden, and control stays with its current owner.
        if self.control.human() {
            let d = self.display.blocking_lock();
            d.extend_deadline(TIMEOUT);
            self.input.release(&d)?;
        }
        self.input = Input::default();
        self.opacity = 0.;
        self.frame.lock().unwrap().window = Default::default();
        self.view = None;
        self.visible.send_replace(false);
        Ok(())
    }

    fn draw(&mut self) -> Result<()> {
        let (window, surface) = self.view.as_mut().unwrap();
        let size = window.inner_size();
        let (Ok(w), Ok(h)) = (size.width.try_into(), size.height.try_into()) else {
            return Ok(());
        };
        surface.resize(w, h).map_err(|e| anyhow!("{e}"))?;
        let mut buffer = surface.buffer_mut().map_err(|e| anyhow!("{e}"))?;
        let human = self.control.human();
        let visible = self.input.visible(human);
        let step = self.fade.elapsed().as_secs_f32() / FADE_SECONDS;
        self.fade = Instant::now();
        self.opacity = if human {
            1.
        } else if visible {
            (self.opacity + step).min(1.)
        } else {
            (self.opacity - step).max(0.)
        };
        let direct = size.width as usize == WIDTH && size.height as usize == HEIGHT;
        let pixels = if direct {
            &mut buffer[..]
        } else {
            &mut self.surface_pixels[..]
        };
        {
            let frame = self.frame.lock().unwrap();
            if frame.pixels.is_empty() {
                pixels.fill(0);
            } else {
                pixels.copy_from_slice(&frame.pixels);
            }
        }
        self.overlay
            .draw(pixels, human, self.input.over(), self.opacity);
        if size.width as usize == WIDTH * 2 && size.height as usize == HEIGHT * 2 {
            for (source, rows) in self
                .surface_pixels
                .as_chunks::<WIDTH>()
                .0
                .iter()
                .zip(buffer.as_chunks_mut::<{ 4 * WIDTH }>().0.iter_mut())
            {
                let (a, b) = rows.split_at_mut(WIDTH * 2);
                for (pair, pixel) in a.as_chunks_mut::<2>().0.iter_mut().zip(source) {
                    *pair = [*pixel; 2];
                }
                b.copy_from_slice(a);
            }
        } else if !direct {
            let width = size.width as usize;
            for (y, row) in buffer.chunks_exact_mut(width).enumerate() {
                let start = y * HEIGHT / size.height as usize * WIDTH;
                for (x, pixel) in row.iter_mut().enumerate() {
                    *pixel = self.surface_pixels[start + x * WIDTH / width];
                }
            }
        }
        window.pre_present_notify();
        buffer.present().map_err(|e| anyhow!("{e}"))?;
        if (visible && self.opacity < 1.) || (!visible && self.opacity > 0.) {
            window.request_redraw();
        }
        Ok(())
    }

    fn event(&mut self, el: &ActiveEventLoop, event: WindowEvent) -> Result<()> {
        let Some((window, _)) = &self.view else {
            return Ok(());
        };
        let human = self.control.human();
        let was_visible = self.input.visible(human);
        let was_over = self.input.over();
        match event {
            WindowEvent::CloseRequested if self.tray_available => return self.hide(),
            WindowEvent::CloseRequested => el.exit(),
            WindowEvent::Resized(_) => window.request_redraw(),
            WindowEvent::RedrawRequested => return self.draw(),
            WindowEvent::Focused(focus) => {
                self.input.lost_focus = !focus;
                if !focus {
                    self.input.armed = false;
                    if human {
                        let d = self.display.blocking_lock();
                        d.extend_deadline(TIMEOUT);
                        self.input.release(&d)?;
                    }
                }
            }
            WindowEvent::CursorEntered { .. } => self.input.lost_focus = false,
            WindowEvent::CursorLeft { .. } => self.input.pointer = None,
            WindowEvent::CursorMoved {
                position: PhysicalPosition { x, y },
                ..
            } => {
                let size = window.inner_size();
                let x = (x * WIDTH as f64 / size.width.max(1) as f64) as i16;
                let y = (y * HEIGHT as f64 / size.height.max(1) as f64) as i16;
                let pos = (x.clamp(0, SIZE.0 - 1), y.clamp(0, SIZE.1 - 1));
                self.input.pointer = Some(pos);
                if human
                    && !self.input.armed
                    && (!self.input.over() || !self.input.buttons.is_empty())
                {
                    let d = self.display.blocking_lock();
                    d.extend_deadline(TIMEOUT);
                    motion(&d, pos.0, pos.1)?;
                }
            }
            WindowEvent::MouseInput {
                button: b, state, ..
            } => {
                let code = match b {
                    MouseButton::Left => 1,
                    MouseButton::Middle => 2,
                    MouseButton::Right => 3,
                    MouseButton::Back => 8,
                    MouseButton::Forward => 9,
                    _ => return Ok(()),
                };
                self.input.mouse(
                    &self.display,
                    &self.control,
                    code,
                    state == ElementState::Pressed,
                )?;
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if !event.repeat => {
                if let Some(code) = event
                    .physical_key
                    .to_scancode()
                    .and_then(|n| u8::try_from(n + 8).ok())
                {
                    self.input.keyboard(
                        &self.display,
                        &self.control,
                        code,
                        event.state == ElementState::Pressed,
                    )?;
                }
            }
            WindowEvent::MouseWheel { delta, .. }
                if human && !self.input.over() && !self.input.armed =>
            {
                self.input.scroll += match delta {
                    MouseScrollDelta::LineDelta(_, y) => f64::from(y),
                    MouseScrollDelta::PixelDelta(p) => p.y / 40.,
                };
                let code = if self.input.scroll > 0. { 4 } else { 5 };
                let d = self.display.blocking_lock();
                d.extend_deadline(TIMEOUT);
                for _ in 0..(self.input.scroll.abs() as usize).min(50) {
                    button(&d, code, true)?;
                    button(&d, code, false)?;
                }
                self.input.scroll = self.input.scroll.fract();
            }
            _ => {}
        }
        let now = self.control.human();
        if was_visible != self.input.visible(now) {
            self.fade = Instant::now();
        }
        if was_visible != self.input.visible(now) || was_over != self.input.over() || human != now {
            window.set_cursor(if self.input.over() {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            });
            window.request_redraw();
        }
        Ok(())
    }
}
impl ApplicationHandler<Action> for App {
    fn resumed(&mut self, _: &ActiveEventLoop) {}

    fn user_event(&mut self, el: &ActiveEventLoop, event: Action) {
        let result = match event {
            Action::Toggle if self.view.is_some() => self.hide(),
            Action::Toggle => self.init(el),
            Action::Available(available) => {
                self.tray_available = available;
                if available || self.view.is_some() {
                    return;
                }
                eprintln!(
                    "System tray unavailable. Showing the window instead. Closing it will quit."
                );
                self.init(el)
            }
            Action::Quit => return el.exit(),
        };
        if let Err(e) = result {
            self.error = Some(e);
            el.exit();
        }
    }

    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if self
            .view
            .as_ref()
            .is_none_or(|(window, _)| window.id() != id)
        {
            return;
        }
        if let Err(e) = self.event(el, event) {
            self.error = Some(e);
            el.exit();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::private_mcp::{start_display, stop_display, Click, Launch, Parameters};
    use x11rb::{
        connection::Connection,
        protocol::{
            xproto::{ChangeWindowAttributesAux, EventMask},
            Event,
        },
    };

    // The private Xauthority file is unique per process.
    static DISPLAY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    #[ignore = "requires a Wayland desktop and Xwayland"]
    async fn close_hides_until_tray_becomes_unavailable() -> Result<()> {
        struct Probe(App);
        impl ApplicationHandler for Probe {
            fn resumed(&mut self, el: &ActiveEventLoop) {
                let app = &mut self.0;
                assert!(app.view.is_none());
                app.user_event(el, Action::Toggle);
                assert!(*app.visible.borrow());
                let id = app.view.as_ref().unwrap().0.id();
                app.control.set(true);
                app.window_event(el, id, WindowEvent::CloseRequested);
                assert!(!el.exiting());
                assert!(app.view.is_none());
                assert!(!*app.visible.borrow());
                assert!(app.control.human());
                app.user_event(el, Action::Available(false));
                let id = app.view.as_ref().unwrap().0.id();
                app.window_event(el, id, WindowEvent::CloseRequested);
                assert!(el.exiting());
            }
            fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
        }

        let _guard = DISPLAY_LOCK.lock().await;
        let (mut host, server, bridge) = start_display().await?;
        let frame = bridge.frame.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<()> {
            let el = EventLoop::builder()
                .with_wayland()
                .with_any_thread(true)
                .build()?;
            let (visible, _rx) = tokio::sync::watch::channel(false);
            let app = App::new(
                "Tray test".into(),
                visible,
                frame,
                server.display,
                server.control,
            )?;
            el.run_app(&mut Probe(app))?;
            Ok(())
        })
        .await;
        stop_display(&mut host).await;
        result?
    }

    #[test]
    fn hover_focus_and_sticky_return() {
        let mut input = Input::default();
        assert!(!input.visible(false));
        input.pointer = Some((50, 80));
        assert!(input.visible(false));
        assert!(!input.over());
        input.pointer = Some((640, 753));
        assert!(input.over());
        input.lost_focus = true;
        assert!(!input.visible(false));
        input.pointer = None;
        assert!(input.visible(true));
        assert!(!input.visible(false));
    }

    #[tokio::test]
    #[ignore = "requires Xwayland and XDG_RUNTIME_DIR"]
    async fn host_handoff_consumes_clicks_and_gates_mcp() -> Result<()> {
        let _guard = DISPLAY_LOCK.lock().await;
        let (mut host, server, bridge) = start_display().await?;
        let click = || {
            Parameters(Click {
                x: 640,
                y: 753,
                button: None,
                click_count: None,
            })
        };
        {
            let d = server.display.lock().await;
            let mask = EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::KEY_PRESS
                | EventMask::KEY_RELEASE;
            d.conn()
                .change_window_attributes(
                    d.root(),
                    &ChangeWindowAttributesAux::new()
                        .event_mask(mask)
                        .background_pixel(0x123456),
                )?
                .check()?;
            d.conn().clear_area(false, d.root(), 0, 0, 0, 0)?.check()?;
        }
        // Verify Xwayland repaints the host via shm. The host renders into
        // its own copy, so the same point on the X root stays unchanged.
        let mut pixels = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                {
                    let frame = bridge.frame.lock().unwrap();
                    if frame
                        .pixels
                        .first()
                        .is_some_and(|p| p & 0xffffff == 0x123456)
                    {
                        break frame.pixels.clone();
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await?;
        let overlay = Overlay::new()?;
        let index = 753 * WIDTH + 640;
        let original = pixels[index];
        overlay.draw(&mut pixels, false, false, 0.);
        assert_eq!(pixels[index], original);
        overlay.draw(&mut pixels, false, false, 1.);
        assert_ne!(pixels[index], original);
        assert_eq!(bridge.frame.lock().unwrap().pixels[index], original);
        let human_click = |server: &crate::private_mcp::Private, point, with_key| {
            let server = server.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut input = Input {
                    pointer: Some(point),
                    ..Default::default()
                };
                for down in [true, false] {
                    input.mouse(&server.display, &server.control, 1, down)?;
                }
                if with_key {
                    for down in [true, false] {
                        input.keyboard(&server.display, &server.control, 38, down)?;
                    }
                }
                Ok(())
            })
        };
        let events = || async {
            let d = server.display.lock().await;
            d.conn().get_input_focus()?.reply()?;
            let mut observed = Vec::new();
            while let Some(event) = d.conn().poll_for_event()? {
                match event {
                    Event::ButtonPress(_) => observed.push("press"),
                    Event::ButtonRelease(_) => observed.push("release"),
                    Event::KeyPress(_) => observed.push("key"),
                    Event::KeyRelease(_) => observed.push("up"),
                    _ => {}
                }
            }
            Ok::<_, anyhow::Error>(observed)
        };
        assert!(!server.control.human());
        human_click(&server, (40, 50), true).await??;
        assert!(events().await?.is_empty());
        // Clicking the same coordinates through MCP must never toggle the host button.
        assert_ne!(server.click(click()).await.is_error, Some(true));
        assert_eq!(events().await?, ["press", "release"]);
        assert!(!server.control.human());
        human_click(&server, (640, 753), false).await??;
        assert!(server.control.human());
        assert_eq!(server.click(click()).await.is_error, Some(true));
        assert_eq!(
            server
                .launch_app(Parameters(Launch {
                    program: "true".into(),
                    args: vec![]
                }))
                .await
                .is_error,
            Some(true)
        );
        assert!(events().await?.is_empty());
        assert_ne!(server.screenshot().await.is_error, Some(true));
        assert_ne!(server.list_windows().await.is_error, Some(true));
        let image = server.display.lock().await.capture_root()?;
        assert_eq!(&image.rgb[index * 3..index * 3 + 3], &[0x12, 0x34, 0x56]);
        human_click(&server, (40, 50), true).await??;
        assert_eq!(events().await?, ["press", "release", "key", "up"]);
        human_click(&server, (640, 753), false).await??;
        assert!(!server.control.human());
        assert!(events().await?.is_empty());
        assert_ne!(server.click(click()).await.is_error, Some(true));
        assert_eq!(events().await?, ["press", "release"]);
        stop_display(&mut host).await;
        Ok(())
    }
}
