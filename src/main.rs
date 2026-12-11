mod app;
mod canvas;
mod gfx;
mod ui;
mod update;

use std::io::{stdout, Stdout, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use ratatui::crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, Terminal};

use app::App;

/// The pixel canvas is on screen (its images must be removed on the way out).
static GRAPHICS: AtomicBool = AtomicBool::new(false);
/// The mouse reports pixel positions (SGR-Pixels, mode 1016).
static PIXEL_MOUSE: AtomicBool = AtomicBool::new(false);

const PIXEL_MOUSE_ON: &[u8] = b"\x1b[?1016h";
const PIXEL_MOUSE_OFF: &[u8] = b"\x1b[?1016l";

fn restore_terminal() {
    let _ = disable_raw_mode();
    let mut out = stdout();
    if GRAPHICS.load(Ordering::Relaxed) {
        let _ = out.write_all(gfx::DELETE_ALL);
    }
    if PIXEL_MOUSE.load(Ordering::Relaxed) {
        let _ = out.write_all(PIXEL_MOUSE_OFF);
    }
    let _ = execute!(out, LeaveAlternateScreen, DisableMouseCapture);
}

fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    execute!(stdout(), EnterAlternateScreen, EnableMouseCapture)?;
    if PIXEL_MOUSE.load(Ordering::Relaxed) {
        // after EnableMouseCapture: the last coordinate encoding asked for wins
        let mut out = stdout();
        out.write_all(PIXEL_MOUSE_ON)?;
        out.flush()?;
    }
    let backend = CrosstermBackend::new(stdout());
    let terminal = Terminal::new(backend)?;
    Ok(terminal)
}

enum Outcome {
    Quit,
    Update,
}

const USAGE: &str = "\
2idraw — paint in the terminal

Usage: 2idraw [--no-graphics]

  --no-graphics   draw with half-block characters even when the terminal
                  supports the kitty graphics protocol (pixel canvas)
";

fn main() -> Result<()> {
    let mut graphics = true;
    for arg in std::env::args().skip(1) {
        match arg.as_str() {
            "--no-graphics" => graphics = false,
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(());
            }
            other => {
                eprint!("unknown option: {other}\n\n{USAGE}");
                std::process::exit(2);
            }
        }
    }

    install_panic_hook();

    let mut app = App::new();

    // Ask the terminal whether it can show real pixels; if so the canvas is
    // drawn with the graphics protocol at pixel resolution (see gfx.rs).
    let mut caps = gfx::Caps::default();
    if graphics {
        enable_raw_mode()?;
        caps = gfx::probe();
        disable_raw_mode()?;
    }
    if let (true, Some(cell)) = (caps.graphics, caps.cell) {
        app.enable_pixels(cell);
        app.term_bg = caps.background;
        GRAPHICS.store(true, Ordering::Relaxed);
        PIXEL_MOUSE.store(caps.pixel_mouse, Ordering::Relaxed);
    }

    let mut rx = update::spawn_check();

    loop {
        let mut terminal = setup_terminal()?;
        let outcome = run(&mut terminal, &mut app, &mut rx, &caps);
        restore_terminal();
        let _ = terminal.show_cursor();
        match outcome? {
            Outcome::Quit => break,
            Outcome::Update => {
                app.update_requested = false;
                println!(
                    "⬆ updating 2idraw ({} → latest)...",
                    &update::BUILD_COMMIT[..update::BUILD_COMMIT.len().min(7)]
                );
                match update::perform_update() {
                    Ok(bin) => {
                        println!("✓ updated — restarting");
                        // unix: replace this process with the new binary
                        #[cfg(unix)]
                        {
                            use std::os::unix::process::CommandExt;
                            let err = std::process::Command::new(&bin)
                                .args(std::env::args_os().skip(1))
                                .exec();
                            eprintln!("restart failed ({err}); run {} manually", bin.display());
                        }
                        #[cfg(not(unix))]
                        {
                            println!("restart 2idraw to use the new version: {}", bin.display());
                        }
                        break;
                    }
                    Err(e) => {
                        app.status = format!("update failed: {e}");
                    } // loop re-enters the TUI
                }
            }
        }
    }

    Ok(())
}

const AUTO_CHECK_EVERY: Duration = Duration::from_secs(300);

fn run(
    terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    app: &mut App,
    rx: &mut std::sync::mpsc::Receiver<update::UpdateStatus>,
    caps: &gfx::Caps,
) -> Result<Outcome> {
    // a fresh alternate screen holds no images: start a new renderer each time
    let mut renderer = app.gfx.then(gfx::Renderer::new);
    let pixel_mouse = PIXEL_MOUSE.load(Ordering::Relaxed);
    let mut last_check = std::time::Instant::now();
    let mut manual_check = false;
    loop {
        if app.check_requested {
            // user pressed U with no update known — re-check now
            app.check_requested = false;
            app.update = update::UpdateStatus::Checking;
            *rx = update::spawn_check();
            last_check = std::time::Instant::now();
            manual_check = true;
        } else if last_check.elapsed() >= AUTO_CHECK_EVERY
            && !matches!(
                app.update,
                update::UpdateStatus::Checking | update::UpdateStatus::Available { .. }
            )
        {
            app.update = update::UpdateStatus::Checking;
            *rx = update::spawn_check();
            last_check = std::time::Instant::now();
            manual_check = false;
        }

        if let Ok(st) = rx.try_recv() {
            match &st {
                update::UpdateStatus::Available { commit } => {
                    let short = &commit[..commit.len().min(7)];
                    app.status = format!("update available ({short}) — press U");
                }
                // only announce quiet results when the user asked for the check
                update::UpdateStatus::UpToDate if manual_check => {
                    app.status = "2idraw is up to date".to_string();
                }
                update::UpdateStatus::CheckFailed(e) if manual_check => {
                    app.status = format!("update check failed: {e}");
                }
                _ => {}
            }
            app.update = st;
        }

        let area = terminal.draw(|f| ui::draw(f, app))?.area;
        if let Some(renderer) = renderer.as_mut() {
            renderer.render(app, area)?;
        }

        let mut resized = false;
        if event::poll(Duration::from_millis(50))? {
            loop {
                match event::read()? {
                    Event::Key(key) => {
                        if key.kind == KeyEventKind::Press {
                            app.handle_key(key);
                        }
                    }
                    Event::Mouse(mut mouse) => {
                        if pixel_mouse {
                            // The position is in pixels, and 0-based where the
                            // parser expects 1-based cells: undo its `- 1`, keep
                            // the pixels for the canvas, hand out cells.
                            let x = mouse.column.wrapping_add(1);
                            let y = mouse.row.wrapping_add(1);
                            app.mouse_px = Some((x, y));
                            mouse.column = x / app.cell_px.0;
                            mouse.row = y / app.cell_px.1;
                        }
                        app.handle_mouse(mouse);
                    }
                    Event::Resize(_, _) => resized = true,
                    _ => {}
                }

                if !event::poll(Duration::from_millis(0))? {
                    break;
                }
            }
        }

        if let (true, Some(renderer)) = (resized, renderer.as_mut()) {
            // the font size may have changed with the window, and ratatui
            // clears the screen (images included) when it sees the new size
            if let Some(cell) = gfx::cell_size(caps) {
                app.set_cell_px(cell);
            }
            renderer.invalidate();
        }

        if app.update_requested {
            return Ok(Outcome::Update);
        }
        if app.quit {
            return Ok(Outcome::Quit);
        }
    }
}
