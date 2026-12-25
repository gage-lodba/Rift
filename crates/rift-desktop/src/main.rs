//! Binary entry point: command-line handling, the winit event loop, and the
//! translation of OS input into the winit-agnostic [`InputState`] the
//! immediate-mode UI consumes.
//!
//! Modes:
//! * windowed (default): a real Vulkan window, presented through a swapchain.
//! * `--screenshot <path>` (development builds and the explicit `preview`
//!   feature only): starts no window, builds one UI frame with preview data and
//!   writes it to a PNG through the offscreen renderer. `--view
//!   home|search|liked|settings|artist|artist-songs|album|playlist` selects the
//!   screen to capture. The shipped release build neither accepts `--preview`
//!   nor contains the placeholder data.
//!
//! Window configuration mirrors the old window config: 1160x740, minimum
//! 940x620, decorations disabled (the app draws its own titlebar), resizable.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod pacing;

#[cfg(any(debug_assertions, feature = "preview"))]
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context;
use pacing::{FramePacer, FRAME_INTERVAL};
use rift_desktop::app::{App, WindowCommand};
use rift_desktop::controller::Controller;
use rift_desktop::gfx;
use rift_desktop::state::ResizeEdge;
use rift_desktop::ui::input::{InputState, Key, KeyInput, Modifiers};
use rift_desktop::ui::{push_ime_text, CursorShape, Rect};
use rift_desktop::{single_instance, window_state};
use tracing::{debug, error, info, warn};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key as WinitKey, ModifiersState, NamedKey};
use winit::window::{CursorIcon, ResizeDirection, Window, WindowId};

/// Default window / reference-screenshot size (matches the old window config).
#[cfg(any(debug_assertions, feature = "preview"))]
const DEFAULT_WIDTH: u32 = 1160;
#[cfg(any(debug_assertions, feature = "preview"))]
const DEFAULT_HEIGHT: u32 = 740;
/// Invisible border around the client area that starts a native window resize.
const RESIZE_BORDER: f32 = 5.0;

/// Whether the window stays hidden until the first frame has been presented.
///
/// A visible window that has not painted yet is composited by the OS as a plain
/// background (bright white on Windows) until the renderer can present, which
/// takes long enough to be visible as a startup "flash" while the app builds its
/// Vulkan context, pipeline and fonts. Hiding the window until that first
/// present means the window appears already showing the dark UI — the same
/// total time to content, without the white rectangle in between. Elsewhere the
/// platform's window servers may not allow a hidden window to be presented to,
/// so the behaviour is Windows-only.
#[cfg(windows)]
const HIDE_WINDOW_UNTIL_FIRST_FRAME: bool = true;
#[cfg(not(windows))]
const HIDE_WINDOW_UNTIL_FIRST_FRAME: bool = false;

/// Show a startup failure in a native Windows dialog.
///
/// The shipped binary is a GUI-subsystem executable: launched from Explorer it
/// has no console, so an error such as "no Vulkan ICD available" would otherwise
/// be visible only in a log nobody sees, and the application would appear to do
/// nothing. The dialog is deliberately Windows-only; Linux/macOS terminals show
/// the existing stderr/tracing output.
#[cfg(windows)]
fn show_startup_error(error: &anyhow::Error) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        MessageBoxW, MB_ICONERROR, MB_OK, MB_SETFOREGROUND,
    };

    let text = format!(
        "Rift could not start.\n\n{error:#}\n\nRift needs a working Vulkan graphics driver. \
         Update the GPU driver, or check that the GPU supports Vulkan."
    );
    let wide =
        |value: &str| -> Vec<u16> { value.encode_utf16().chain(std::iter::once(0)).collect() };
    let text = wide(&text);
    let title = wide("Rift — startup error");
    // SAFETY: both pointers reference live, NUL-terminated UTF-16 buffers for
    // the duration of the synchronous MessageBoxW call.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
        );
    }
}

/// Milliseconds elapsed since `main` started, for the `startup:` diagnostics.
///
/// Every startup log is measured from this one instant (not from the point the
/// subsystem happened to be built), so the numbers can simply be subtracted to
/// attribute time to a stage, and the last one is the real time-to-first-frame a
/// launch costs.
fn startup_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn main() -> anyhow::Result<()> {
    // Started before logging init: everything from here on is startup cost the
    // user waits for.
    let process_start = Instant::now();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("rift=debug,rift_desktop=debug")
            }),
        )
        .init();

    let args = Args::parse(std::env::args().skip(1))?;
    info!("rift-desktop starting: {args:?}");

    // Development-only one-shot capture: it creates no window, backend, threads
    // or user data, so it must keep working while a normal Rift instance is
    // running (that is exactly when developers take acceptance screenshots).
    // The single-instance guard below therefore applies to the windowed app only.
    #[cfg(any(debug_assertions, feature = "preview"))]
    if let Some(path) = args.screenshot.clone() {
        return run_screenshot(&args, &path, process_start);
    }

    // A second instance exits immediately: the old build used a shell-level
    // single-instance plugin to focus the running window; the native app just
    // refuses to start a rival audio thread/GPU context (documented in
    // docs/native-platform.md).
    let _single_instance = match single_instance::acquire() {
        Ok(guard) => guard,
        Err(single_instance::AcquireError::AlreadyRunning) => {
            info!("another Rift instance is already running; exiting");
            eprintln!("Rift is already running.");
            return Ok(());
        }
        // The guard could not be created at all (unwritable data directory,
        // full disk, bad RIFT_DATA_DIR). Starting without it risks two writers,
        // and claiming "already running" would be a lie the user cannot act
        // on — fail with the real reason instead.
        Err(error @ single_instance::AcquireError::Unavailable(_)) => {
            anyhow::bail!("{error}");
        }
    };

    run_windowed(args, process_start)
}

// ---------------------------------------------------------------------------
// Command line
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Args {
    /// Dev-only placeholder data (the old `RIFT_PREVIEW=1`). `false` in the
    /// shipped release build, where the dev flags are rejected before this is
    /// ever set.
    preview: bool,
    /// One-shot offscreen capture target (development builds / `preview` feature).
    #[cfg(any(debug_assertions, feature = "preview"))]
    screenshot: Option<PathBuf>,
    /// Capture size for `--screenshot` (defaults to 1160x740).
    #[cfg(any(debug_assertions, feature = "preview"))]
    size: (u32, u32),
    /// Which preview screen to capture.
    #[cfg(any(debug_assertions, feature = "preview"))]
    view: Option<String>,
    /// Pointer position for the deterministic screenshot (logical px), used to
    /// reproduce hover states in the reference screenshot.
    #[cfg(any(debug_assertions, feature = "preview"))]
    pointer: Option<(f32, f32)>,
    /// Device pixel ratio for `--screenshot` (default 1.0; 1.25/1.5 exercise the
    /// `HiDPI` text-atlas path).
    #[cfg(any(debug_assertions, feature = "preview"))]
    scale: f32,
}

/// Whether the old `RIFT_PREVIEW` environment switch is set to an enabling
/// value (`1`/anything non-empty and not `0`).
fn preview_env_requested() -> bool {
    std::env::var("RIFT_PREVIEW")
        .map(|value| !value.is_empty() && value != "0")
        .unwrap_or(false)
}

impl Args {
    /// Parse the development-build command line.
    ///
    /// Development builds (and explicitly `preview`-featured ones) understand
    /// the capture flags and the old `RIFT_PREVIEW` switch, and can process
    /// several arguments in one invocation. The shipped release parser below has
    /// no flags to accept, so it does not share this loop: keeping the loop
    /// here only where arguments are actually accepted is also what keeps
    /// clippy's `never_loop`/`while_let_on_iterator` out of the release build.
    #[cfg(any(debug_assertions, feature = "preview"))]
    fn parse(mut args: impl Iterator<Item = String>) -> anyhow::Result<Self> {
        let mut parsed = Args {
            preview: preview_env_requested(),
            size: (DEFAULT_WIDTH, DEFAULT_HEIGHT),
            scale: 1.0,
            ..Args::default()
        };
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--preview" | "--demo" => parsed.preview = true,
                "--live" => parsed.preview = false,
                "--screenshot" => {
                    let path = args
                        .next()
                        .context("--screenshot needs an output path argument")?;
                    parsed.screenshot = Some(PathBuf::from(path));
                }
                "--view" => {
                    parsed.view = Some(args.next().context("--view needs a screen name")?);
                }
                "--pointer" => {
                    let value = args.next().context("--pointer needs an x,y argument")?;
                    let (x, y) = value
                        .split_once(',')
                        .context("--pointer must look like 700,407")?;
                    parsed.pointer = Some((
                        x.trim().parse().context("invalid --pointer x")?,
                        y.trim().parse().context("invalid --pointer y")?,
                    ));
                }
                "--scale" => {
                    let value = args.next().context("--scale needs a factor like 1.5")?;
                    parsed.scale = value.trim().parse().context("invalid --scale factor")?;
                    if !(0.5..=4.0).contains(&parsed.scale) {
                        anyhow::bail!("--scale must be between 0.5 and 4.0");
                    }
                }
                "--size" => {
                    let value = args.next().context("--size needs a WxH argument")?;
                    let (w, h) = value
                        .split_once('x')
                        .or_else(|| value.split_once('X'))
                        .context("--size must look like 1160x740")?;
                    parsed.size = (
                        w.parse().context("invalid --size width")?,
                        h.parse().context("invalid --size height")?,
                    );
                }
                "-h" | "--help" => {
                    println!(
                        "rift-music [--preview] [--screenshot <path>] [--view <name>] [--size WxH]\n\
                         \n\
                         Vanilla launch opens the Rift window. --screenshot renders one frame\n\
                         offscreen (preview data unless --live) to a PNG and exits."
                    );
                    std::process::exit(0);
                }
                other => anyhow::bail!("unknown argument {other:?} (try --help)"),
            }
        }
        Ok(parsed)
    }

    /// Parse the shipped release command line.
    ///
    /// There are no developer flags in this build, and every one of them is
    /// rejected with the same message the old per-arm release code produced;
    /// only the help flag (`-h`/`--help`) and an empty command line succeed.
    /// Because no argument can be accepted and then let parsing continue, the
    /// first one decides everything and this is an `if let`, not a loop.
    #[cfg(not(any(debug_assertions, feature = "preview")))]
    fn parse(mut args: impl Iterator<Item = String>) -> anyhow::Result<Self> {
        if preview_env_requested() {
            anyhow::bail!(
                "RIFT_PREVIEW is a development-only option and is not available in release builds"
            );
        }
        if let Some(arg) = args.next() {
            match arg.as_str() {
                "--preview" | "--demo" => anyhow::bail!(
                    "--preview is a development-only option and is not available in release builds"
                ),
                "--live" | "--screenshot" | "--view" | "--pointer" | "--scale" | "--size" => {
                    anyhow::bail!(
                        "{arg} is a development-only option and is not available in release builds"
                    )
                }
                "-h" | "--help" => {
                    println!("rift-music\n\nVanilla launch opens the Rift window.");
                    std::process::exit(0);
                }
                other => anyhow::bail!("unknown argument {other:?} (try --help)"),
            }
        }
        Ok(Self::default())
    }
}

// ---------------------------------------------------------------------------
// Offscreen screenshot mode (development builds / explicit `preview` feature)
// ---------------------------------------------------------------------------

#[cfg(any(debug_assertions, feature = "preview"))]
fn run_screenshot(
    args: &Args,
    path: &std::path::Path,
    process_start: Instant,
) -> anyhow::Result<()> {
    let (logical_w, logical_h) = args.size;
    let scale = args.scale;
    let physical_w = (logical_w as f32 * scale).round() as u32;
    let physical_h = (logical_h as f32 * scale).round() as u32;
    let mut app = App::new(args.preview, Controller::new_preview());
    if let Some(view) = &args.view {
        app.set_preview_view(view);
    }
    // Let the first frame settle the UI memory (fonts, hover state, …).
    app.tick();
    // The reference screenshot has the pointer hovering the first
    // "Recently played" row; use that position by default so hover-revealed
    // controls are reproduced deterministically.
    let (pointer_x, pointer_y) = args.pointer.unwrap_or((700.0, 407.0));
    let input = InputState {
        viewport: Rect::new(0.0, 0.0, logical_w as f32, logical_h as f32),
        scale_factor: scale,
        time: 1.0,
        delta_time: 1.0 / 60.0,
        mouse_pos: (pointer_x, pointer_y),
        mouse_in_window: true,
        ..InputState::default()
    };
    let paint = app.frame(input);
    gfx::screenshot(physical_w, physical_h, scale, &paint, path)?;
    info!(
        "wrote {physical_w}x{physical_h} screenshot (scale {scale}) to {} (+{:.1} ms)",
        path.display(),
        startup_ms(process_start)
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Windowed mode
// ---------------------------------------------------------------------------

fn run_windowed(args: Args, process_start: Instant) -> anyhow::Result<()> {
    let event_loop = EventLoop::new().context("could not create the winit event loop")?;
    debug!(
        "startup: winit event loop created +{:.1} ms",
        startup_ms(process_start)
    );
    event_loop.set_control_flow(ControlFlow::WaitUntil(
        Instant::now() + Duration::from_millis(16),
    ));
    let mut app = NativeApp::new(args, process_start);
    event_loop.run_app(&mut app).context("event loop failed")?;
    if app.device_lost {
        // Not a clean exit: say why the window went away, and exit non-zero.
        anyhow::bail!(
            "the graphics device was lost (driver reset or update, or the GPU was removed); \
             Rift had to close — start it again to pick the session back up"
        );
    }
    Ok(())
}

struct NativeApp {
    args: Args,
    window: Option<Arc<Window>>,
    renderer: Option<gfx::Renderer>,
    app: Option<App>,
    input: InputState,
    started: Instant,
    /// When `main` started; only used for the one-time startup diagnostics.
    process_start: Instant,
    /// Whether the first successfully presented frame has been logged.
    first_frame_logged: bool,
    /// Whether the window is currently shown (see [`HIDE_WINDOW_UNTIL_FIRST_FRAME`]).
    window_shown: bool,
    last_frame: Instant,
    /// When backend events were last drained into the UI state ([`App::tick`]).
    /// A drawn frame ticks first, so this only falls behind while no frames are
    /// being drawn (see [`HIDDEN_TICK_INTERVAL`]).
    last_tick: Instant,
    /// A frame reported the graphics device lost. That is fatal by design
    /// (`gfx::DeviceLost`): the loop exits, and [`ApplicationHandler::exiting`]
    /// skips the renderer's normal teardown.
    device_lost: bool,
    /// Consecutive failed frames and when one was last logged, so a renderer
    /// that fails every frame logs a line every few seconds, not sixty a second.
    render_failures: u32,
    last_render_error_log: Option<Instant>,
    /// Decides when the next frame is due and whether it needs drawing.
    pacer: FramePacer,
    last_cursor: Option<CursorIcon>,
    /// Mouse position in physical px, for edge hit-testing. `None` until the
    /// window has reported a cursor position: before that, `(0, 0)` would look
    /// like the top-left resize border and the first click would start a resize.
    mouse_physical: Option<PhysicalPosition<f64>>,
    /// Last persisted window geometry (native replacement for the old shell's
    /// window-state plugin).
    window_state: window_state::WindowState,
    /// Whether `window_state` came from disk and should be restored on create.
    has_saved_window_state: bool,
    /// Last IME candidate anchor sent to the window (physical px), so a steady
    /// caret does not call `set_ime_cursor_area` every frame.
    last_ime_area: Option<(i32, i32, u32, u32)>,
}

impl NativeApp {
    fn new(args: Args, process_start: Instant) -> Self {
        let saved = window_state::WindowState::load_default();
        let has_saved_window_state = saved.is_some();
        let window_state = saved.unwrap_or_default();
        Self {
            args,
            window: None,
            renderer: None,
            app: None,
            input: InputState::default(),
            started: Instant::now(),
            process_start,
            first_frame_logged: false,
            window_shown: !HIDE_WINDOW_UNTIL_FIRST_FRAME,
            last_frame: Instant::now(),
            last_tick: Instant::now(),
            device_lost: false,
            render_failures: 0,
            last_render_error_log: None,
            pacer: FramePacer::new(Instant::now()),
            last_cursor: None,
            mouse_physical: None,
            window_state,
            has_saved_window_state,
            last_ime_area: None,
        }
    }

    fn create_window(&mut self, event_loop: &ActiveEventLoop) -> anyhow::Result<()> {
        let icon_started = Instant::now();
        let icon = window_icon();
        debug!(
            "startup: window icon decode {:.1} ms",
            icon_started.elapsed().as_secs_f64() * 1000.0
        );
        // Restore the last session's size if there is one, otherwise the old
        // Legacy default (1160x740, centred by the OS, min 940x620).
        let (width, height) = if self.window_state.width >= 1 && self.window_state.height >= 1 {
            self.window_state.size()
        } else {
            window_state::DEFAULT_SIZE
        };
        let mut attributes = Window::default_attributes()
            .with_title("Rift")
            .with_inner_size(LogicalSize::new(width as f64, height as f64))
            .with_min_inner_size(LogicalSize::new(
                window_state::MIN_WIDTH as f64,
                window_state::MIN_HEIGHT as f64,
            ))
            .with_decorations(false)
            .with_resizable(true)
            .with_visible(!HIDE_WINDOW_UNTIL_FIRST_FRAME);
        if let Some(icon) = icon {
            attributes = attributes.with_window_icon(Some(icon));
        }
        // Launcher identity: the Wayland `app_id` / X11 `WM_CLASS` that names the
        // installed `Rift.desktop` entry, and so the window's taskbar icon.
        #[cfg(target_os = "linux")]
        let attributes = with_linux_launcher_identity(attributes);
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .context("could not create the Rift window")?,
        );
        // Allow IME for the window so CJK input methods and soft keyboards can
        // start a composition: winit only emits `WindowEvent::Ime` while IME is
        // allowed, and it suppresses `KeyboardInput` during a preedit. The window
        // is the right granularity here — focus decides which text field (if any)
        // consumes the resulting `InputState::text` — and winit has no
        // per-widget IME API. Keeping it enabled for the window's lifetime also
        // avoids tearing down the platform IME context when focus moves between
        // fields.
        window.set_ime_allowed(true);
        if self.has_saved_window_state {
            // Position and maximized flag are applied after creation; the size is
            // already in the attributes above.
            window_state::restore(&window, &self.window_state);
        } else if let Some(monitor) = window.primary_monitor() {
            // The old window had `"center": true`; winit has no centering
            // attribute, so do it once from the monitor's logical size.
            let scale = monitor.scale_factor();
            let screen = monitor.size().to_logical::<f64>(scale);
            let origin = monitor.position().to_logical::<f64>(scale);
            let (x, y) = centered_on_monitor(
                (origin.x, origin.y),
                (screen.width, screen.height),
                (width as f64, height as f64),
            );
            window.set_outer_position(LogicalPosition::new(x, y));
        }
        // The UI context's expensive part is parsing the six embedded font
        // faces (CPU-only, independent of the window and the backend). Parse
        // them on a worker thread while this thread is inside the Vulkan
        // renderer construction, so two otherwise-serial costs overlap; the join
        // below is then usually already finished. `Ui` itself is not `Send` (it
        // owns the clipboard hook), so only `Fonts` crosses the thread boundary;
        // the icon prewarm is cheap and stays on this thread in `Ui::new_with_fonts`.
        let fonts_started = Instant::now();
        let fonts_worker = std::thread::Builder::new()
            .name("rift-font-init".into())
            .spawn(rift_desktop::text::Fonts::new)
            .ok();
        let renderer =
            gfx::Renderer::new(window.clone()).context("could not create the Vulkan renderer")?;
        debug!(
            "startup: Vulkan renderer +{:.1} ms",
            startup_ms(self.process_start)
        );
        let ui = match fonts_worker {
            Some(worker) => match worker.join() {
                Ok(fonts) => rift_desktop::ui::Ui::new_with_fonts(fonts),
                Err(_) => {
                    warn!("the font-init thread panicked; loading fonts inline");
                    rift_desktop::ui::Ui::new()
                }
            },
            None => rift_desktop::ui::Ui::new(),
        };
        debug!(
            "startup: ui context joined +{:.1} ms ({:.1} ms wall on this thread)",
            startup_ms(self.process_start),
            fonts_started.elapsed().as_secs_f64() * 1000.0
        );

        // The backend is constructed after the window so Windows media
        // integration can attach to its HWND. If it fails, the app still opens in
        // a degraded preview-ish mode with the error visible as a toast.
        //
        // Preview mode (`--preview` / RIFT_PREVIEW) never constructs the backend:
        // it must render only the deterministic placeholder data, exactly like the
        // old dev-only mode the reference screenshots came from.
        let hwnd = native_window_handle(&window);
        let (controller, backend_error) = if self.args.preview {
            (Controller::new_preview(), None)
        } else {
            match Controller::new(hwnd) {
                Ok(controller) => (controller, None),
                Err(error) => {
                    warn!("backend unavailable, continuing without it: {error:#}");
                    (Controller::new_preview(), Some(format!("{error:#}")))
                }
            }
        };
        debug!(
            "startup: backend controller +{:.1} ms",
            startup_ms(self.process_start)
        );
        let mut app = App::new_with_ui(self.args.preview, controller, ui);
        debug!(
            "startup: app state + fonts +{:.1} ms",
            startup_ms(self.process_start)
        );
        if let Some(error) = backend_error {
            app.toast_error(error);
        }

        self.window = Some(window);
        self.renderer = Some(renderer);
        self.app = Some(app);
        self.started = Instant::now();
        self.last_frame = Instant::now();
        info!("window created (+{:.1} ms)", startup_ms(self.process_start));
        // A hidden window does not get the platform paint message that normally
        // drives the first redraw, so present the first frame explicitly here and
        // only then let `redraw` reveal the window (see
        // HIDE_WINDOW_UNTIL_FIRST_FRAME). If the first present fails, `redraw`
        // still reveals the window, so the failure is visible and retried.
        if !self.window_shown {
            self.redraw(event_loop);
        }
        Ok(())
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        let (Some(window), Some(renderer), Some(app)) = (
            self.window.as_ref(),
            self.renderer.as_mut(),
            self.app.as_mut(),
        ) else {
            return;
        };
        let now = self.started.elapsed().as_secs_f64();
        self.input.time = now;
        self.input.delta_time = self.pacer.delta_time(self.last_frame.elapsed());
        self.last_frame = Instant::now();
        let scale = window.scale_factor() as f32;
        let size = window.inner_size();
        self.input.scale_factor = scale;
        self.input.viewport = Rect::new(
            0.0,
            0.0,
            size.width as f32 / scale,
            size.height as f32 / scale,
        );

        app.tick();
        self.last_tick = Instant::now();
        // The titlebar draws a restore glyph while the window is maximized; the
        // state field is owned by the UI model, so mirror the window's real
        // state into it before the frame is composed (winit tracks it for us,
        // and the UI cannot query the window).
        app.state.window_maximized = window.is_maximized();
        let paint = app.frame(self.input.clone());
        sync_ime_cursor(window, app.ime_cursor_area(), &mut self.last_ime_area);
        let rendered = if self.pacer.needs_present(&paint, Instant::now()) {
            let rendered = renderer.frame(&paint);
            if frame_was_presented(&rendered) {
                self.pacer.presented(paint, Instant::now());
            } else {
                self.pacer.not_presented();
            }
            Some(rendered)
        } else {
            // The same picture is already on screen.
            None
        };
        match rendered {
            None | Some(Ok(gfx::FrameOutcome::Skipped)) => {}
            Some(Ok(gfx::FrameOutcome::Presented)) => {
                self.render_failures = 0;
                if !self.first_frame_logged {
                    self.first_frame_logged = true;
                    info!(
                        "startup: first frame presented +{:.1} ms",
                        startup_ms(self.process_start)
                    );
                }
            }
            Some(Err(error)) => {
                self.render_failures = self.render_failures.saturating_add(1);
                let since_last_log = self.last_render_error_log.map(|at| at.elapsed());
                if render_error_log_due(self.render_failures, since_last_log) {
                    self.last_render_error_log = Some(Instant::now());
                    error!(
                        consecutive = self.render_failures,
                        "render failed: {error:#}"
                    );
                }
                // A lost device fails every frame from here on, and there is
                // deliberately no recovery path (see `gfx::DeviceLost`). Leave
                // the loop instead of freezing the window and logging forever:
                // `exiting` still saves the window geometry and lets the
                // backend persist the session, so a restart resumes it.
                if gfx::is_device_lost(&error) && !self.device_lost {
                    self.device_lost = true;
                    error!("the graphics device was lost; closing ({error:#})");
                    event_loop.exit();
                }
            }
        }
        // Reveal the window with its first painted frame already in the
        // swapchain (Windows path; see HIDE_WINDOW_UNTIL_FIRST_FRAME). Showing it
        // even after a failed first present keeps a broken renderer diagnosable
        // instead of leaving an invisible process running.
        if !self.window_shown {
            self.window_shown = true;
            window.set_visible(true);
            debug!(
                "startup: window shown (painted) +{:.1} ms",
                startup_ms(self.process_start)
            );
            // The window was created hidden and only shown now, so it may not be
            // the OS foreground window. A user launch grants this process
            // foreground rights; request activation (after the window is up and
            // the timing line is out, so the request itself cannot delay the
            // reveal) so it comes to the front instead of opening behind
            // whatever had focus.
            window.focus_window();
        }
        let mut pointer_handed_to_os = false;
        for command in app.take_window_commands() {
            pointer_handed_to_os |= run_window_command(window, event_loop, command);
        }
        let cursor = cursor_for(app.cursor_shape, self.edge_at(window));
        if self.last_cursor != Some(cursor) {
            window.set_cursor(cursor);
            self.last_cursor = Some(cursor);
        }
        self.input.end_frame();
        // After `end_frame` (which clears the one-frame edges), so the flag this
        // raises is seen by the *next* frame instead of being wiped here.
        if pointer_handed_to_os {
            apply_pointer_grab_lost(&mut self.input);
        }
        // Chain the next frame directly only while the display paces the loop
        // (presenting blocks on it). Every other frame is `about_to_wait`'s, on a
        // timer: a picture at rest, an animation nobody is interacting with, and
        // above all a frame that was not presented, where an immediate redraw
        // would run tick + a full UI build flat out — a pegged core, and one
        // `render failed` log line per iteration.
        if self.pacer.interval(Instant::now()).is_zero() {
            self.pacer.asking();
            window.request_redraw();
        }
    }

    /// Which window edge the pointer is over (for the undecorated resize border).
    fn edge_at(&self, window: &Window) -> Option<ResizeEdge> {
        // No cursor position has been reported yet (the window just appeared and
        // the mouse has not moved): there is no edge under the pointer.
        let mouse = self.mouse_physical?;
        let size = window.inner_size();
        let scale = window.scale_factor();
        resize_edge(
            (mouse.x / scale, mouse.y / scale),
            (size.width as f64 / scale, size.height as f64 / scale),
            window.is_maximized() || window.fullscreen().is_some(),
        )
    }
}

/// The resize edge under a pointer at logical `(x, y)` in a window of logical
/// `(width, height)`, or `None` away from the border.
///
/// A maximized or fullscreen window has no resize border: its edges are the
/// screen edges, exactly where the pointer lands when it is flung at the Close
/// button, the top of the titlebar or the scrollbar. Treating that strip as a
/// border there swallowed those presses (and showed resize arrows over them).
fn resize_edge(
    (x, y): (f64, f64),
    (width, height): (f64, f64),
    fills_screen: bool,
) -> Option<ResizeEdge> {
    if fills_screen {
        return None;
    }
    let border = RESIZE_BORDER as f64;
    let left = x <= border;
    let right = x >= width - border;
    let top = y <= border;
    let bottom = y >= height - border;
    match (left, right, top, bottom) {
        (true, _, true, _) => Some(ResizeEdge::TopLeft),
        (_, true, true, _) => Some(ResizeEdge::TopRight),
        (true, _, _, true) => Some(ResizeEdge::BottomLeft),
        (_, true, _, true) => Some(ResizeEdge::BottomRight),
        (true, _, _, _) => Some(ResizeEdge::Left),
        (_, true, _, _) => Some(ResizeEdge::Right),
        (_, _, true, _) => Some(ResizeEdge::Top),
        (_, _, _, true) => Some(ResizeEdge::Bottom),
        _ => None,
    }
}

/// Whether the held modifiers make a key press a shortcut rather than text.
///
/// A "pure" shortcut modifier suppresses text (Ctrl+C, Alt+F4, Cmd+Q must stay
/// shortcuts and not type). Two layout mechanisms use the same keys to *type*
/// and must not be suppressed:
///
/// * AltGr is reported as ctrl+alt on Windows; treating that pair as a
///   shortcut would make '@', '{', '€', … untypable on many layouts.
/// * On macOS, Option is the third-level shift: Option+L / Option+2 / … produce
///   '@', '{', '[', '€' on many non-US layouts, so `alt` alone is not a
///   shortcut modifier there (Cmd and Ctrl still are).
fn is_shortcut_chord(modifiers: Modifiers, macos: bool) -> bool {
    let alt_graph = modifiers.ctrl && modifiers.alt;
    if alt_graph {
        return false;
    }
    let alt_is_shortcut = modifiers.alt && !macos;
    modifiers.ctrl || modifiers.super_key || alt_is_shortcut
}

impl ApplicationHandler for NativeApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            if let Err(error) = self.create_window(event_loop) {
                error!("startup failed: {error:#}");
                #[cfg(windows)]
                show_startup_error(&error);
                event_loop.exit();
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if window.id() != window_id {
            return;
        }
        let now = Instant::now();
        if matches!(event, WindowEvent::RedrawRequested) {
            self.pacer.redrawing(now);
        } else {
            // Any other event can change what the window shows, or means that
            // somebody is using it. The redraw is asked for right here because
            // `about_to_wait` does not run while Windows moves or resizes the
            // window; a frame that did not present still waits for its timer.
            self.pacer.wake(now);
            if self.pacer.interval(now).is_zero() {
                self.pacer.asking();
                window.request_redraw();
            }
        }
        match event {
            // Every way out (the OS close request here, the titlebar's own
            // Close button, a fatal startup error) ends in `exiting`, which
            // records and saves the window geometry exactly once.
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                self.input.viewport = logical_viewport(&window, size);
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize((size.width, size.height));
                }
                window_state::track(&window, &mut self.window_state);
            }
            WindowEvent::Moved(_) => {
                window_state::track(&window, &mut self.window_state);
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                self.input.viewport = logical_viewport(&window, window.inner_size());
                window_state::track(&window, &mut self.window_state);
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            WindowEvent::CursorMoved { position, .. } => {
                self.mouse_physical = Some(position);
                let scale = window.scale_factor();
                self.input.mouse_pos = ((position.x / scale) as f32, (position.y / scale) as f32);
                self.input.mouse_in_window = true;
            }
            WindowEvent::CursorEntered { .. } => {
                self.input.mouse_in_window = true;
            }
            WindowEvent::CursorLeft { .. } => {
                self.input.mouse_in_window = false;
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let pressed = state == ElementState::Pressed;
                // The undecorated resize border wins over the UI underneath it.
                // Only a left press starts a resize: right/middle clicks belong
                // to the UI even near the edge (the old window behaved the same).
                if pressed && button == MouseButton::Left {
                    if let Some(edge) = self.edge_at(&window) {
                        if run_resize(&window, edge) {
                            self.input.mouse_left_pressed = false;
                            return;
                        }
                    }
                }
                match button {
                    MouseButton::Left => {
                        if pressed {
                            self.input.mouse_left_pressed = true;
                        } else {
                            self.input.mouse_left_released = true;
                        }
                        self.input.mouse_left_down = pressed;
                    }
                    MouseButton::Right => {
                        if pressed {
                            self.input.mouse_right_pressed = true;
                        } else {
                            self.input.mouse_right_released = true;
                        }
                        self.input.mouse_right_down = pressed;
                    }
                    MouseButton::Middle => {
                        if pressed {
                            self.input.mouse_middle_pressed = true;
                        } else {
                            self.input.mouse_middle_released = true;
                        }
                        self.input.mouse_middle_down = pressed;
                    }
                    _ => {}
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = scroll_delta(delta, window.scale_factor());
                self.input.scroll.0 += dx;
                self.input.scroll.1 += dy;
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.input.modifiers = modifiers_from(modifiers.state());
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                let modifiers = self.input.modifiers;
                let key = map_key(&event.logical_key);
                if let Some(key) = key {
                    self.input.keys.push(KeyInput {
                        key,
                        pressed,
                        repeat: event.repeat,
                        modifiers,
                    });
                }
                // `event.text` is what the OS keyboard layout produced, so it is
                // also valid on OS key-repeat events: a held key must type
                // repeatedly in a focused text field. Shortcut chords do not
                // type (see `is_shortcut_chord` for the AltGr / macOS Option
                // exceptions). Control characters (e.g. Ctrl+letter on X11) are
                // dropped separately.
                let shortcut_modifier = is_shortcut_chord(modifiers, cfg!(target_os = "macos"));
                if pressed && !shortcut_modifier {
                    if let Some(text) = &event.text {
                        push_ime_text(&mut self.input, text);
                    }
                }
            }
            // IME commits (CJK composition results, soft-keyboard/dead-key
            // commits) are text-producing events of their own: winit delivers a
            // composition result only through `Ime::Commit` and suppresses
            // `KeyboardInput` during the preedit, while a plain key press
            // arrives only as `KeyEvent::text` (this is winit's documented
            // "use both" contract; the only platform where winit still emits a
            // `KeyboardInput` for an IME-processed key is Windows, and there it
            // reports the key as `NamedKey::Process`, which `map_key` below
            // already ignores and which carries no `text`). Appending both is
            // therefore correct, and a per-frame "same text twice" dedupe would
            // be a heuristic that can swallow legitimately repeated characters
            // ("aa"). `push_ime_text` keeps the control-character filtering of
            // the keyboard path.
            //
            // `Ime::Preedit` is intentionally not inserted: the UI has no
            // composition preview field and `InputState` is frozen, so the
            // committed string is what reaches `InputState::text`. `Enabled` /
            // `Disabled` carry no text.
            WindowEvent::Ime(Ime::Commit(text)) => {
                push_ime_text(&mut self.input, &text);
            }
            WindowEvent::Ime(Ime::Preedit(..) | Ime::Enabled | Ime::Disabled) => {}
            WindowEvent::Focused(focused) => {
                if !focused {
                    apply_focus_lost(&mut self.input);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // When occluded, winit stops delivering RedrawRequested. No frames means
        // nothing drains the backend's event channel or runs the reachability
        // probe (both live in `App::tick`), so a hidden window would let hours of
        // progress/queue/library events pile up and replay them in one burst when
        // it is shown again. Tick on a slow timer whenever the frame path has not
        // done it recently.
        if hidden_tick_due(self.last_tick.elapsed()) {
            if let Some(app) = self.app.as_mut() {
                app.tick();
            }
            self.last_tick = Instant::now();
        }
        self.pacer.timer_ran();
        let now = Instant::now();
        let interval = self.pacer.interval(now);
        let remaining = interval.saturating_sub(self.last_frame.elapsed());
        if remaining.is_zero() {
            if let Some(window) = &self.window {
                self.pacer.asking();
                window.request_redraw();
            }
            // Asked again after this if no frame comes (a hidden window).
            event_loop.set_control_flow(ControlFlow::WaitUntil(now + interval.max(FRAME_INTERVAL)));
        } else {
            event_loop.set_control_flow(ControlFlow::WaitUntil(now + remaining));
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // Release GPU resources before the window (and its surface) goes away,
        // persist the window geometry, then stop backend threads cleanly.
        //
        // Remember the live geometry one last time: an exit can arrive between
        // a move/resize and its tracked event, and the titlebar's Close button
        // (the normal way out of this undecorated window) exits without any
        // window event at all. Saving here, and only here, also means one write
        // per exit instead of one from `CloseRequested` plus this one.
        if let Some(window) = self.window.as_ref() {
            window_state::track(window, &mut self.window_state);
        }
        window_state::save_on_exit(&self.window_state);
        if self.device_lost {
            // The normal teardown waits on the device (`shutdown`, and the
            // drops of the frame futures and the swapchain behind it), and
            // vulkano *unwraps* those waits: on a lost device they panic. The
            // device is gone and the process is about to end, so the dead
            // renderer is leaked instead of destroyed.
            std::mem::forget(self.renderer.take());
        } else if let Some(renderer) = self.renderer.as_mut() {
            renderer.shutdown();
        }
        if let Some(app) = self.app.as_mut() {
            app.controller.shutdown();
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Top-left position that centres a window of `window` size on a monitor whose
/// top-left corner is `origin` in the desktop's coordinate space.
///
/// The monitor's own origin matters: the primary monitor is not always at
/// `(0, 0)` (a second display placed to its left or above shifts it), and
/// centring from the size alone put the first-launch window on that other
/// display. A window larger than the monitor is pinned to the monitor's corner
/// rather than hanging off its top/left.
fn centered_on_monitor(origin: (f64, f64), screen: (f64, f64), window: (f64, f64)) -> (f64, f64) {
    (
        origin.0 + ((screen.0 - window.0) * 0.5).max(0.0),
        origin.1 + ((screen.1 - window.1) * 0.5).max(0.0),
    )
}

/// How often a renderer that keeps failing is logged.
const RENDER_ERROR_LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Whether a failed frame should be logged: the first of a streak always, the
/// rest at most once per [`RENDER_ERROR_LOG_INTERVAL`]. A renderer that fails
/// every frame would otherwise write a line per frame for as long as it is
/// broken.
fn render_error_log_due(consecutive_failures: u32, since_last_log: Option<Duration>) -> bool {
    consecutive_failures <= 1
        || since_last_log.is_none_or(|elapsed| elapsed >= RENDER_ERROR_LOG_INTERVAL)
}

/// How stale [`App::tick`] may get before the event loop runs it without a
/// frame. Far longer than a frame, so a visible window (which ticks every
/// frame) never takes this path; short enough that a hidden one stays current.
const HIDDEN_TICK_INTERVAL: Duration = Duration::from_millis(250);

/// Whether the event loop should drain backend events itself because no frame
/// has done so for [`HIDDEN_TICK_INTERVAL`].
fn hidden_tick_due(since_last_tick: Duration) -> bool {
    since_last_tick >= HIDDEN_TICK_INTERVAL
}

/// Whether the display is pacing the loop, i.e. whether this frame reached it.
/// A minimised window, a swapchain that has to be rebuilt first and a failed
/// frame all leave the loop unpaced; treating any of them as presented redraws
/// flat out on a full CPU core.
fn frame_was_presented(rendered: &anyhow::Result<gfx::FrameOutcome>) -> bool {
    matches!(rendered, Ok(gfx::FrameOutcome::Presented))
}

fn logical_viewport(window: &Window, size: PhysicalSize<u32>) -> Rect {
    let scale = window.scale_factor() as f32;
    Rect::new(
        0.0,
        0.0,
        size.width as f32 / scale,
        size.height as f32 / scale,
    )
}

/// Run one window command. Returns `true` when the command handed the pointer
/// to the OS for an interactive move/resize, which voids the UI's press latch
/// (see [`apply_pointer_grab_lost`]).
fn run_window_command(
    window: &Window,
    event_loop: &ActiveEventLoop,
    command: WindowCommand,
) -> bool {
    match command {
        WindowCommand::Drag => match window.drag_window() {
            Ok(()) => true,
            Err(error) => {
                warn!("window drag failed: {error}");
                false
            }
        },
        WindowCommand::Minimize => {
            window.set_minimized(true);
            false
        }
        WindowCommand::ToggleMaximize => {
            window.set_maximized(!window.is_maximized());
            false
        }
        WindowCommand::Close => {
            event_loop.exit();
            false
        }
        WindowCommand::BeginResize(edge) => run_resize(window, edge),
    }
}

fn run_resize(window: &Window, edge: ResizeEdge) -> bool {
    let direction = match edge {
        ResizeEdge::Left => ResizeDirection::West,
        ResizeEdge::Right => ResizeDirection::East,
        ResizeEdge::Top => ResizeDirection::North,
        ResizeEdge::Bottom => ResizeDirection::South,
        ResizeEdge::TopLeft => ResizeDirection::NorthWest,
        ResizeEdge::TopRight => ResizeDirection::NorthEast,
        ResizeEdge::BottomLeft => ResizeDirection::SouthWest,
        ResizeEdge::BottomRight => ResizeDirection::SouthEast,
    };
    match window.drag_resize_window(direction) {
        Ok(()) => true,
        Err(error) => {
            warn!("window resize failed: {error}");
            false
        }
    }
}

/// Position the OS IME candidate window at the focused text field's caret.
///
/// The framework reports a logical-pixel caret rectangle; winit wants physical
/// pixels relative to the window. Calling this only when the rounded physical
/// anchor actually changes keeps a steady caret from re-sending it 60 times a
/// second. No focused text input means no call: the candidate window stays where
/// it last was until focus moves back to a field.
fn sync_ime_cursor(window: &Window, area: Option<Rect>, last: &mut Option<(i32, i32, u32, u32)>) {
    let Some(area) = area else {
        return;
    };
    let scale = window.scale_factor();
    let position = PhysicalPosition::new(
        (area.x * scale as f32).round() as i32,
        (area.y * scale as f32).round() as i32,
    );
    let size = PhysicalSize::new(
        ((area.w * scale as f32).round() as u32).max(1),
        ((area.h * scale as f32).round() as u32).max(1),
    );
    let key = (position.x, position.y, size.width, size.height);
    if *last != Some(key) {
        window.set_ime_cursor_area(position, size);
        *last = Some(key);
    }
}

fn cursor_for(cursor: CursorShape, edge: Option<ResizeEdge>) -> CursorIcon {
    if let Some(edge) = edge {
        return match edge {
            ResizeEdge::Left | ResizeEdge::Right => CursorIcon::EwResize,
            ResizeEdge::Top | ResizeEdge::Bottom => CursorIcon::NsResize,
            ResizeEdge::TopLeft | ResizeEdge::BottomRight => CursorIcon::NwseResize,
            ResizeEdge::TopRight | ResizeEdge::BottomLeft => CursorIcon::NeswResize,
        };
    }
    match cursor {
        CursorShape::Default => CursorIcon::Default,
        CursorShape::Pointer => CursorIcon::Pointer,
        CursorShape::Text => CursorIcon::Text,
        CursorShape::Grab => CursorIcon::Grab,
        CursorShape::Grabbing => CursorIcon::Grabbing,
        CursorShape::ResizeH => CursorIcon::EwResize,
        CursorShape::ResizeV => CursorIcon::NsResize,
        CursorShape::NotAllowed => CursorIcon::NotAllowed,
        CursorShape::Crosshair => CursorIcon::Crosshair,
    }
}

fn modifiers_from(state: ModifiersState) -> Modifiers {
    Modifiers {
        shift: state.shift_key(),
        ctrl: state.control_key(),
        alt: state.alt_key(),
        super_key: state.super_key(),
    }
}

fn map_key(key: &WinitKey) -> Option<Key> {
    use winit::keyboard::Key as K;
    Some(match key {
        K::Named(NamedKey::Space) => Key::Space,
        K::Named(NamedKey::Enter) => Key::Enter,
        K::Named(NamedKey::Escape) => Key::Escape,
        K::Named(NamedKey::Backspace) => Key::Backspace,
        K::Named(NamedKey::Delete) => Key::Delete,
        K::Named(NamedKey::Tab) => Key::Tab,
        K::Named(NamedKey::ArrowLeft) => Key::Left,
        K::Named(NamedKey::ArrowRight) => Key::Right,
        K::Named(NamedKey::ArrowUp) => Key::Up,
        K::Named(NamedKey::ArrowDown) => Key::Down,
        K::Named(NamedKey::Home) => Key::Home,
        K::Named(NamedKey::End) => Key::End,
        K::Named(NamedKey::PageUp) => Key::PageUp,
        K::Named(NamedKey::PageDown) => Key::PageDown,
        K::Named(NamedKey::Insert) => Key::Insert,
        K::Character(text) => Key::Char(text.chars().next()?.to_ascii_lowercase()),
        _ => return None,
    })
}

/// A wheel or touchpad delta in logical px, the unit of [`InputState::scroll`].
///
/// A wheel notch is a fixed 40 logical px. A touchpad reports *physical* pixels,
/// so it is divided by the scale like the pointer position; passed through
/// as-is, content moved twice as far as the fingers on a 200% display.
fn scroll_delta(delta: MouseScrollDelta, scale: f64) -> (f32, f32) {
    match delta {
        MouseScrollDelta::LineDelta(x, y) => (x * 40.0, y * 40.0),
        MouseScrollDelta::PixelDelta(pos) => ((pos.x / scale) as f32, (pos.y / scale) as f32),
    }
}

/// Drop in-flight input when the window loses focus.
///
/// The OS releases held keys/buttons while we are not focused, so their release
/// edges are never delivered. Clear the held state **without synthesizing a
/// release edge** and raise the one-frame [`InputState::focus_lost`] flag:
/// `Ui::begin_frame` uses it to drop stale press/drag latches, so the first
/// click after refocusing is a fresh press instead of a swallowed one.
fn apply_focus_lost(input: &mut InputState) {
    input.keys.clear();
    apply_pointer_grab_lost(input);
}

/// Void the held pointer state after the OS took the pointer away.
///
/// An interactive window move/resize (`Window::drag_window` /
/// `drag_resize_window`) hands the pointer grab to the compositor or window
/// manager, and the button release that ends the gesture goes to *it*: Wayland
/// and X11 deliver none to the client, and winit documents the same for macOS.
/// Without this the titlebar's press stays latched (`mouse_left_down` true, the
/// UI's `active` widget set) and the first click after every window move is
/// swallowed, exactly the failure the focus-loss path exists to prevent — so it
/// is handled the same way: buttons are released **without a synthetic release
/// edge** and the one-frame [`InputState::focus_lost`] flag tells
/// `Ui::begin_frame` (and the retained drag latches in the screens) to drop the
/// stale press. A platform that does deliver the release afterwards only adds a
/// release edge nothing is latched on.
fn apply_pointer_grab_lost(input: &mut InputState) {
    input.mouse_left_down = false;
    input.mouse_right_down = false;
    input.mouse_middle_down = false;
    input.mouse_left_pressed = false;
    input.mouse_right_pressed = false;
    input.mouse_middle_pressed = false;
    input.mouse_left_released = false;
    input.mouse_right_released = false;
    input.mouse_middle_released = false;
    input.focus_lost = true;
}

/// Load the window icon from the app assets, embedded at build
/// time so the binary is self-contained.
fn window_icon() -> Option<winit::window::Icon> {
    static ICON_PNG: &[u8] = include_bytes!("../assets/icons/128x128.png");
    let image = image::load_from_memory(ICON_PNG).ok()?.into_rgba8();
    let (width, height) = image.dimensions();
    winit::window::Icon::from_rgba(image.into_raw(), width, height).ok()
}

/// Give the window the identity of the installed Linux launcher entry.
///
/// Without this winit leaves the Wayland `app_id` unset and derives the X11
/// `WM_CLASS` from `argv[0]`, so a compositor cannot associate the window with
/// `Rift.desktop`: the taskbar entry would not group under the launcher, its
/// icon would not be used, and the entry's `StartupWMClass` would never match.
/// Both winit platform extensions write the same `ApplicationName`, whose
/// `general` field is the Wayland `app_id` / X11 `WM_CLASS` class and whose
/// `instance` field is the X11 `WM_CLASS` instance
/// ([`rift_desktop::BINARY_NAME`]); calling both documents that the identity
/// covers either backend.
#[cfg(target_os = "linux")]
fn with_linux_launcher_identity(
    attributes: winit::window::WindowAttributes,
) -> winit::window::WindowAttributes {
    use winit::platform::{wayland::WindowAttributesExtWayland, x11::WindowAttributesExtX11};
    let attributes = WindowAttributesExtWayland::with_name(
        attributes,
        rift_desktop::APP_ID,
        rift_desktop::BINARY_NAME,
    );
    WindowAttributesExtX11::with_name(attributes, rift_desktop::APP_ID, rift_desktop::BINARY_NAME)
}

/// Native window handle for OS media integration (SMTC on Windows).
fn native_window_handle(window: &Window) -> Option<isize> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a frame that reached the display may chain the next one directly.
    #[test]
    fn a_frame_that_was_not_presented_does_not_pace_the_loop() {
        assert!(frame_was_presented(&Ok(gfx::FrameOutcome::Presented)));
        assert!(!frame_was_presented(&Ok(gfx::FrameOutcome::Skipped)));
        assert!(!frame_was_presented(&Err(anyhow::anyhow!("surface lost"))));
    }

    /// A touchpad must scroll the same logical distance at every display scale;
    /// a wheel notch does not depend on the scale at all.
    #[test]
    fn touchpad_scrolling_is_converted_to_logical_pixels() {
        let pixels = |x, y| MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(x, y));
        assert_eq!(scroll_delta(pixels(10.0, -30.0), 1.0), (10.0, -30.0));
        assert_eq!(scroll_delta(pixels(20.0, -60.0), 2.0), (10.0, -30.0));
        let notch = MouseScrollDelta::LineDelta(0.0, -1.0);
        assert_eq!(scroll_delta(notch, 1.0), scroll_delta(notch, 2.0));
        assert_eq!(scroll_delta(notch, 2.0), (0.0, -40.0));
    }

    /// Focus loss releases held buttons/keys eagerly but must not fake a release
    /// edge (the UI clears its own latch from `focus_lost` instead).
    #[test]
    fn apply_focus_lost_releases_state_without_a_synthetic_release_edge() {
        let mut input = InputState {
            mouse_left_down: true,
            mouse_left_pressed: true,
            mouse_right_down: true,
            keys: vec![KeyInput {
                key: Key::Space,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::default(),
            }],
            ..InputState::default()
        };

        apply_focus_lost(&mut input);

        assert!(input.focus_lost, "the one-frame flag is raised");
        assert!(!input.mouse_left_down && !input.mouse_right_down);
        assert!(!input.mouse_left_pressed && !input.mouse_right_pressed);
        assert!(
            !input.mouse_left_released && !input.mouse_right_released,
            "no synthetic release edge; the UI clears its latch instead"
        );
        assert!(input.keys.is_empty(), "held keys are released");
    }

    /// The 5 px border resizes a normal window but must not exist on a
    /// maximized/fullscreen one, where it sits under the Close button, the top
    /// of the titlebar and the scrollbar.
    #[test]
    fn a_window_that_fills_the_screen_has_no_resize_border() {
        let size = (1160.0, 740.0);
        let corner = (1158.0, 2.0);
        assert!(matches!(
            resize_edge(corner, size, false),
            Some(ResizeEdge::TopRight)
        ));
        assert!(matches!(
            resize_edge((600.0, 3.0), size, false),
            Some(ResizeEdge::Top)
        ));
        assert!(resize_edge((600.0, 300.0), size, false).is_none());
        for point in [corner, (600.0, 3.0), (2.0, 300.0), (600.0, 738.0)] {
            assert!(
                resize_edge(point, size, true).is_none(),
                "no border at {point:?} while maximized"
            );
        }
    }

    /// A window move/resize hands the pointer to the OS and its release never
    /// reaches us: the held buttons are dropped without a release edge and the
    /// UI is told to drop its press latch. Keyboard state is left alone (unlike
    /// a focus loss).
    #[test]
    fn a_pointer_grab_handed_to_the_os_releases_buttons_without_an_edge() {
        let held_key = KeyInput {
            key: Key::Space,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::default(),
        };
        let mut input = InputState {
            mouse_left_down: true,
            mouse_right_down: true,
            keys: vec![held_key],
            ..InputState::default()
        };
        apply_pointer_grab_lost(&mut input);
        assert!(!input.mouse_left_down && !input.mouse_right_down);
        assert!(!input.mouse_left_released, "no synthetic release edge");
        assert!(input.focus_lost, "the UI drops its press latch next frame");
        assert_eq!(input.keys.len(), 1, "key events are not a pointer matter");
    }

    /// A renderer failing every frame logs the first failure and then
    /// periodically, not every frame.
    #[test]
    fn repeated_render_errors_are_logged_at_a_bounded_rate() {
        assert!(render_error_log_due(1, None), "the first failure is logged");
        assert!(
            render_error_log_due(1, Some(Duration::from_millis(10))),
            "a new streak is logged even right after the last one"
        );
        assert!(!render_error_log_due(2, Some(Duration::from_millis(16))));
        assert!(!render_error_log_due(300, Some(Duration::from_secs(4))));
        assert!(render_error_log_due(300, Some(RENDER_ERROR_LOG_INTERVAL)));
    }

    /// A drawn frame ticks the app, so the event loop only ticks on its own
    /// once frames have stopped for a while (a hidden/occluded window).
    #[test]
    fn the_event_loop_ticks_only_when_frames_have_stopped() {
        assert!(!hidden_tick_due(Duration::ZERO));
        assert!(!hidden_tick_due(FRAME_INTERVAL));
        assert!(hidden_tick_due(HIDDEN_TICK_INTERVAL));
        assert!(hidden_tick_due(Duration::from_secs(60)));
    }

    /// First-launch centring is relative to the primary monitor's own origin,
    /// which is not `(0, 0)` when another display sits to its left or above.
    #[test]
    fn first_launch_centring_respects_the_monitor_origin() {
        let window = (1160.0, 740.0);
        assert_eq!(
            centered_on_monitor((0.0, 0.0), (1920.0, 1080.0), window),
            (380.0, 170.0)
        );
        assert_eq!(
            centered_on_monitor((1920.0, -200.0), (2560.0, 1440.0), window),
            (1920.0 + 700.0, -200.0 + 350.0)
        );
        // Larger than the monitor: pinned to its corner, not off-screen.
        assert_eq!(
            centered_on_monitor((1920.0, 0.0), (800.0, 600.0), window),
            (1920.0, 0.0)
        );
    }

    /// Shortcut chords do not type, but the two "third level" mechanisms do:
    /// AltGr (ctrl+alt) everywhere and Option (alt alone) on macOS.
    #[test]
    fn layout_modifiers_still_type_text() {
        let mods = |ctrl, alt, super_key| Modifiers {
            ctrl,
            alt,
            super_key,
            ..Modifiers::default()
        };
        for macos in [false, true] {
            assert!(!is_shortcut_chord(Modifiers::default(), macos));
            assert!(is_shortcut_chord(mods(true, false, false), macos), "Ctrl");
            assert!(is_shortcut_chord(mods(false, false, true), macos), "Super");
            assert!(!is_shortcut_chord(mods(true, true, false), macos), "AltGr");
        }
        assert!(is_shortcut_chord(mods(false, true, false), false), "Alt");
        assert!(
            !is_shortcut_chord(mods(false, true, false), true),
            "Option composes characters on macOS"
        );
        assert!(
            is_shortcut_chord(mods(false, true, true), true),
            "Cmd+Option is still a shortcut"
        );
    }
}
