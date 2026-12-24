use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;

use nexus_proto::stream::v1::{InputAction, InputEvent, InputEventType, MouseButton};

use crate::decode::DecodedFrame;

/// Where a window position lands in the picture, if it lands in the picture at all.
///
/// The picture is fitted and centred in the canvas (the same `fit_within` the decoder used), so a
/// position in the bars around it, or outside the window, is not on the picture and yields `None`.
pub fn window_to_picture(
    pos: (f64, f64),
    canvas: (u32, u32),
    src: (u32, u32),
) -> Option<(u32, u32)> {
    let (cw, ch) = canvas;
    let (sw, sh) = src;
    if sw == 0 || sh == 0 || cw == 0 || ch == 0 {
        return None;
    }
    let (fw, fh) = crate::decode::fit_within(sw, sh, cw, ch);
    let x0 = ((cw - fw) / 2) as f64;
    let y0 = ((ch - fh) / 2) as f64;
    let (dx, dy) = (pos.0 - x0, pos.1 - y0);
    if dx < 0.0 || dy < 0.0 || dx >= fw as f64 || dy >= fh as f64 {
        return None;
    }
    let x = ((dx * sw as f64 / fw as f64) as u32).min(sw - 1);
    let y = ((dy * sh as f64 / fh as f64) as u32).min(sh - 1);
    Some((x, y))
}

/// Scroll-wheel movement as the protocol wants it: positive is up, in whole notches.
pub fn wheel_notches(delta: (f32, f32), pixel_delta: bool) -> i32 {
    let y = if pixel_delta { delta.1 / 40.0 } else { delta.1 };
    if y == 0.0 {
        0
    } else if y > 0.0 {
        (y.round() as i32).max(1)
    } else {
        (y.round() as i32).min(-1)
    }
}

/// Decoded frame display using winit + pixels.
///
/// The pixel buffer always matches the window's size, so the window can be resized freely: the
/// decoder fits and centres the picture into a canvas of that size (see
/// [`ViewerDisplay::target_size`]) and nothing here stretches it.
pub struct ViewerDisplay {
    pub width: u32,
    pub height: u32,
    running: Arc<AtomicBool>,
    frame_tx: mpsc::Sender<DecodedFrame>,
    input_rx: mpsc::Receiver<InputEvent>,
    /// The window's size in pixels, `width << 32 | height`, kept current by the window thread.
    target: Arc<AtomicU64>,
}

impl ViewerDisplay {
    pub fn new(width: u32, height: u32, host_device_id: &str) -> Result<Self> {
        let (frame_tx, frame_rx) = mpsc::channel::<DecodedFrame>();
        let (input_tx, input_rx) = mpsc::channel::<InputEvent>();
        let running = Arc::new(AtomicBool::new(true));
        let running_clone = running.clone();
        let target = Arc::new(AtomicU64::new(pack(width, height)));
        let target_clone = target.clone();

        let title = format!("Nexus — {host_device_id}");
        let title_c = title.clone();

        std::thread::spawn(move || {
            use pixels::{Pixels, SurfaceTexture};
            use winit::application::ApplicationHandler;
            use winit::dpi::{LogicalSize, PhysicalSize};
            use winit::event::{MouseScrollDelta, WindowEvent};
            use winit::event_loop::ActiveEventLoop;
            use winit::platform::x11::EventLoopBuilderExtX11;
            use winit::window::{Window, WindowId};

            struct DisplayApp {
                window: Option<Arc<Window>>,
                pixels: Option<Pixels>,
                frame_rx: mpsc::Receiver<DecodedFrame>,
                input_tx: mpsc::Sender<InputEvent>,
                running: Arc<AtomicBool>,
                target: Arc<AtomicU64>,
                title: String,
                latest_frame: Option<DecodedFrame>,
                start_width: u32,
                start_height: u32,
                /// Where the pointer is on the picture, or `None` when it is off it.
                cursor: Option<(u32, u32)>,
                /// The window has been shaped to the picture's aspect once.
                shaped: bool,
            }

            impl DisplayApp {
                fn canvas(&self) -> (u32, u32) {
                    unpack(self.target.load(Ordering::Relaxed))
                }

                fn src(&self) -> (u32, u32) {
                    self.latest_frame
                        .as_ref()
                        .map_or((0, 0), |f| (f.src_width, f.src_height))
                }

                fn send(&self, ev: InputEvent) {
                    self.input_tx.send(ev).ok();
                }

                fn pointer_event(&self, action: InputAction, button: MouseButton) -> InputEvent {
                    let (x, y) = self.cursor.unwrap_or((0, 0));
                    InputEvent {
                        event_type: InputEventType::Mouse as i32,
                        key_code: 0,
                        x,
                        y,
                        button: button as i32,
                        action: action as i32,
                        scroll_delta: 0,
                    }
                }
            }

            impl ApplicationHandler for DisplayApp {
                fn resumed(&mut self, event_loop: &ActiveEventLoop) {
                    if self.window.is_some() {
                        return;
                    }
                    let win_attrs = Window::default_attributes()
                        .with_title(&self.title)
                        .with_inner_size(LogicalSize::new(
                            self.start_width as f64,
                            self.start_height as f64,
                        ));
                    let window = event_loop
                        .create_window(win_attrs)
                        .expect("failed to create window");
                    let window = Arc::new(window);

                    let size = window.inner_size();
                    self.target
                        .store(pack(size.width, size.height), Ordering::Relaxed);
                    let surface_texture = SurfaceTexture::new(size.width, size.height, &*window);
                    let px = Pixels::new(size.width.max(1), size.height.max(1), surface_texture)
                        .expect("failed to create pixels");

                    self.window = Some(window);
                    self.pixels = Some(px);
                }

                fn window_event(
                    &mut self,
                    event_loop: &ActiveEventLoop,
                    _window_id: WindowId,
                    event: WindowEvent,
                ) {
                    match event {
                        WindowEvent::CloseRequested => {
                            self.running.store(false, Ordering::Relaxed);
                            event_loop.exit();
                        }
                        WindowEvent::Resized(size) => {
                            // A minimised window reports zero; keep the last real size.
                            if size.width > 0 && size.height > 0 {
                                if let Some(px) = self.pixels.as_mut() {
                                    let _ = px.resize_surface(size.width, size.height);
                                    let _ = px.resize_buffer(size.width, size.height);
                                }
                                self.target
                                    .store(pack(size.width, size.height), Ordering::Relaxed);
                                self.latest_frame = None;
                            }
                        }
                        WindowEvent::RedrawRequested => {
                            if let Some(ref mut px) = self.pixels {
                                let dst = px.frame_mut();
                                match self.latest_frame {
                                    // Only a frame cut for the current canvas is copied: one from
                                    // before a resize would be the wrong shape.
                                    Some(ref f) if f.data.len() == dst.len() => {
                                        dst.copy_from_slice(&f.data)
                                    }
                                    _ => dst.fill(0),
                                }
                                if px.render().is_err() {
                                    self.running.store(false, Ordering::Relaxed);
                                    event_loop.exit();
                                }
                            }
                        }
                        WindowEvent::KeyboardInput { event: kev, .. } => {
                            let code = match kev.physical_key {
                                winit::keyboard::PhysicalKey::Code(c) => {
                                    crate::keymap::evdev_code(c)
                                }
                                _ => None,
                            };
                            let Some(key_code) = code else { return };
                            if kev.repeat {
                                return;
                            }
                            let action = match kev.state {
                                winit::event::ElementState::Pressed => InputAction::Press,
                                winit::event::ElementState::Released => InputAction::Release,
                            };
                            self.send(InputEvent {
                                event_type: InputEventType::Keyboard as i32,
                                key_code,
                                x: 0,
                                y: 0,
                                button: MouseButton::None as i32,
                                action: action as i32,
                                scroll_delta: 0,
                            });
                        }
                        WindowEvent::CursorMoved { position, .. } => {
                            self.cursor = window_to_picture(
                                (position.x, position.y),
                                self.canvas(),
                                self.src(),
                            );
                            if self.cursor.is_some() {
                                self.send(self.pointer_event(InputAction::Move, MouseButton::None));
                            }
                        }
                        WindowEvent::CursorLeft { .. } => self.cursor = None,
                        WindowEvent::MouseInput { state, button, .. } => {
                            let btn = match button {
                                winit::event::MouseButton::Left => MouseButton::Left,
                                winit::event::MouseButton::Right => MouseButton::Right,
                                winit::event::MouseButton::Middle => MouseButton::Middle,
                                _ => return,
                            };
                            let action = match state {
                                winit::event::ElementState::Pressed => InputAction::Press,
                                winit::event::ElementState::Released => InputAction::Release,
                            };
                            // A press on the bars is not a press on the picture. A release is
                            // always sent so a drag that ended outside is not left held.
                            if action == InputAction::Press && self.cursor.is_none() {
                                return;
                            }
                            self.send(self.pointer_event(action, btn));
                        }
                        WindowEvent::MouseWheel { delta, .. } => {
                            if self.cursor.is_none() {
                                return;
                            }
                            let notches = match delta {
                                MouseScrollDelta::LineDelta(x, y) => wheel_notches((x, y), false),
                                MouseScrollDelta::PixelDelta(p) => {
                                    wheel_notches((p.x as f32, p.y as f32), true)
                                }
                            };
                            if notches != 0 {
                                let mut ev =
                                    self.pointer_event(InputAction::Scroll, MouseButton::None);
                                ev.scroll_delta = notches;
                                self.send(ev);
                            }
                        }
                        _ => {}
                    }
                }

                fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
                    // The viewer was dropped (the stream ended): close the window with it.
                    if !self.running.load(Ordering::Relaxed) {
                        event_loop.exit();
                        return;
                    }
                    while let Ok(frame) = self.frame_rx.try_recv() {
                        self.latest_frame = Some(frame);
                    }
                    // Shape the window to the picture once, so a phone opens upright, not in a
                    // widescreen window with bars either side.
                    if !self.shaped {
                        if let (Some(w), Some(f)) =
                            (self.window.as_ref(), self.latest_frame.as_ref())
                        {
                            if f.src_width > 0 {
                                let (fw, fh) =
                                    crate::decode::fit_within(f.src_width, f.src_height, 1280, 800);
                                let _ = w.request_inner_size(PhysicalSize::new(fw, fh));
                                self.shaped = true;
                            }
                        }
                    }
                    if let Some(ref window) = self.window {
                        window.request_redraw();
                    }
                }
            }

            let event_loop = winit::event_loop::EventLoop::builder()
                .with_any_thread(true)
                .build()
                .unwrap();

            let mut app = DisplayApp {
                window: None,
                pixels: None,
                frame_rx,
                input_tx,
                running: running_clone,
                target: target_clone,
                title: title_c,
                latest_frame: None,
                start_width: width,
                start_height: height,
                cursor: None,
                shaped: false,
            };

            event_loop.run_app(&mut app).unwrap();
        });

        Ok(Self {
            width,
            height,
            running,
            frame_tx,
            input_rx,
            target,
        })
    }

    /// Send a decoded frame to the display window.
    pub fn render(&mut self, frame: DecodedFrame) -> Result<()> {
        self.frame_tx.send(frame).ok();
        Ok(())
    }

    /// The window's current size in pixels: what the decoder should fit the picture into.
    pub fn target_size(&self) -> (u32, u32) {
        unpack(self.target.load(Ordering::Relaxed))
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    /// Poll for input events from the winit event loop.
    pub fn poll_input(&mut self) -> Option<InputEvent> {
        self.input_rx.try_recv().ok()
    }
}

impl Drop for ViewerDisplay {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

fn pack(w: u32, h: u32) -> u64 {
    (w as u64) << 32 | h as u64
}

fn unpack(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t5_headless_window_creation() {
        let display = ViewerDisplay::new(1280, 720, "test-device").unwrap();
        assert_eq!(display.width, 1280);
        assert_eq!(display.height, 720);
        assert!(display.is_running());

        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(display.is_running());
    }

    #[test]
    fn a_point_on_the_picture_maps_to_its_pixel() {
        // A 820x1280 phone in a 1000x1000 window: 640x1000 picture, 180px bar each side.
        let (fw, fh) = crate::decode::fit_within(820, 1280, 1000, 1000);
        assert_eq!((fw, fh), (640, 1000));
        assert_eq!(
            window_to_picture((180.0, 0.0), (1000, 1000), (820, 1280)),
            Some((0, 0))
        );
        let mid = window_to_picture((500.0, 500.0), (1000, 1000), (820, 1280)).unwrap();
        assert!((mid.0 as i32 - 410).abs() <= 2 && (mid.1 as i32 - 640).abs() <= 2);
    }

    #[test]
    fn the_bars_around_the_picture_are_not_the_picture() {
        assert_eq!(
            window_to_picture((100.0, 500.0), (1000, 1000), (820, 1280)),
            None
        );
        assert_eq!(
            window_to_picture((900.0, 500.0), (1000, 1000), (820, 1280)),
            None
        );
    }

    #[test]
    fn outside_the_window_or_before_a_picture_exists_is_nothing() {
        assert_eq!(
            window_to_picture((-1.0, 5.0), (1000, 1000), (820, 1280)),
            None
        );
        assert_eq!(window_to_picture((5.0, 5.0), (1000, 1000), (0, 0)), None);
    }

    #[test]
    fn the_last_pixel_stays_inside_the_picture() {
        let (x, y) = window_to_picture((819.0, 999.0), (1000, 1000), (820, 1280)).unwrap();
        assert!(x < 820 && y < 1280);
    }

    #[test]
    fn wheel_notches_are_whole_and_signed() {
        assert_eq!(wheel_notches((0.0, 1.0), false), 1);
        assert_eq!(wheel_notches((0.0, -2.0), false), -2);
        assert_eq!(wheel_notches((0.0, 0.3), false), 1);
        assert_eq!(wheel_notches((0.0, 0.0), false), 0);
        assert_eq!(wheel_notches((0.0, 80.0), true), 2);
    }
}
