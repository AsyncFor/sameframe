//! The window, the pacing loop and the numbers.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_callback, wl_compositor, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::wp::presentation_time::client::{wp_presentation, wp_presentation_feedback};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

use crate::gpu::Gpu;

const WIDTH: i32 = 640;
const HEIGHT: i32 = 480;
/// Frames ignored while the window appears and its buffers are allocated.
const WARMUP: u32 = 10;
const MEASURE: Duration = Duration::from_millis(600);
/// Measuring stops here even after a slow start.
const STOP: Duration = Duration::from_millis(1000);
/// The process ends here, whatever happens.
const LIMIT: Duration = Duration::from_millis(1300);

#[derive(Default)]
struct State {
    configured: bool,
    frame_due: bool,
    measuring: bool,
    last_frame: Option<Instant>,
    /// Milliseconds between frame callbacks.
    intervals: Vec<f64>,
    /// Milliseconds from commit to the Windows compositor.
    latencies: Vec<f64>,
    refresh: Option<Duration>,
    /// Feedbacks not answered yet.
    outstanding: u32,
    discarded: u32,
}

/// One committed frame awaiting its feedback.
struct Sample {
    measured: bool,
    committed: Duration,
}

pub fn run() -> Result<()> {
    let start = Instant::now();
    std::thread::spawn(|| {
        std::thread::sleep(LIMIT);
        eprintln!("sameframe-bench: timed out; is the window minimized or the screen off?");
        std::process::exit(1);
    });

    let connection =
        Connection::connect_to_env().context("no Wayland compositor: run `sameframe bench`")?;
    let (globals, mut queue) = registry_queue_init::<State>(&connection)?;
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=6, ())?;
    let shell: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=1, ())?;
    let presentation: wp_presentation::WpPresentation = globals
        .bind(&qh, 1..=1, ())
        .context("the compositor has no wp_presentation: run `sameframe install`")?;
    let surface = compositor.create_surface(&qh, ());
    let toplevel = shell
        .get_xdg_surface(&surface, &qh, ())
        .get_toplevel(&qh, ());
    toplevel.set_title("sameframe bench".into());
    toplevel.set_app_id("sameframe-bench".into());
    surface.commit();

    let mut state = State::default();
    while !state.configured {
        queue.blocking_dispatch(&mut state)?;
    }
    let gpu = Gpu::new(&connection, &surface, WIDTH, HEIGHT)?;

    let mut frame = 0;
    let mut measured_from = None;
    state.frame_due = true;
    loop {
        while !state.frame_due {
            queue.blocking_dispatch(&mut state)?;
        }
        state.frame_due = false;
        if frame == WARMUP {
            state.measuring = true;
            measured_from = Some(Instant::now());
        }
        let done = measured_from.is_some_and(|from: Instant| from.elapsed() >= MEASURE);
        if done || start.elapsed() >= STOP {
            break;
        }
        surface.frame(&qh, ());
        let sample = Sample {
            measured: state.measuring,
            committed: monotonic(),
        };
        presentation.feedback(&surface, &qh, sample);
        state.outstanding += 1;
        gpu.draw(frame)?;
        frame += 1;
    }
    let measured = measured_from
        .context("too few frames to measure; is the window minimized?")?
        .elapsed();
    let drain = Instant::now();
    while state.outstanding > 0 && drain.elapsed() < Duration::from_millis(100) {
        queue.roundtrip(&mut state)?;
    }
    report(&mut state, measured, &gpu.renderer);
    Ok(())
}

fn report(state: &mut State, measured: Duration, renderer: &str) {
    let frames = state.intervals.len();
    let period = state.refresh.map_or(0.0, |d| d.as_secs_f64() * 1000.0);
    let hz = if period > 0.0 { 1000.0 / period } else { 0.0 };
    let late = state
        .intervals
        .iter()
        .filter(|&&interval| period > 0.0 && interval > period * 1.5)
        .count();
    println!("sameframe bench: {WIDTH}x{HEIGHT}, {renderer}, display {hz:.1} Hz");
    println!("                avg    p50    p99    max");
    let fps = frames as f64 / measured.as_secs_f64();
    row(
        "frame time",
        &mut state.intervals,
        &format!("{fps:.1} fps, {late} late"),
    );
    row(
        "latency",
        &mut state.latencies,
        &format!(
            "commit to Windows compositor, {} discarded",
            state.discarded
        ),
    );
}

/// One line of milliseconds.
fn row(name: &str, values: &mut [f64], note: &str) {
    if values.is_empty() {
        println!("{name:<11} no samples   ({note})");
        return;
    }
    values.sort_by(f64::total_cmp);
    let last = values.len() - 1;
    let average = values.iter().sum::<f64>() / values.len() as f64;
    println!(
        "{name:<11} {average:>7.2}{:>7.2}{:>7.2}{:>7.2}  ms  ({note})",
        values[last / 2],
        values[last * 99 / 100],
        values[last],
    );
}

/// `CLOCK_MONOTONIC`, the clock of the compositor's presentation feedback.
fn monotonic() -> Duration {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes one timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    Duration::new(now.tv_sec as u64, now.tv_nsec as u32)
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let now = Instant::now();
        if let Some(last) = state.last_frame.replace(now)
            && state.measuring
        {
            state.intervals.push((now - last).as_secs_f64() * 1000.0);
        }
        state.frame_due = true;
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, Sample> for State {
    fn event(
        state: &mut Self,
        _: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        sample: &Sample,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                ..
            } => {
                state.outstanding -= 1;
                if refresh > 0 {
                    state.refresh = Some(Duration::from_nanos(refresh.into()));
                }
                if sample.measured {
                    let seconds = u64::from(tv_sec_hi) << 32 | u64::from(tv_sec_lo);
                    let presented = Duration::new(seconds, tv_nsec);
                    let latency = presented.saturating_sub(sample.committed);
                    state.latencies.push(latency.as_secs_f64() * 1000.0);
                }
            }
            wp_presentation_feedback::Event::Discarded => {
                state.outstanding -= 1;
                state.discarded += u32::from(sample.measured);
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        shell: &xdg_wm_base::XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        surface: &xdg_surface::XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

delegate_noop!(State: ignore wl_compositor::WlCompositor);
delegate_noop!(State: ignore wl_surface::WlSurface);
delegate_noop!(State: ignore xdg_toplevel::XdgToplevel);
delegate_noop!(State: ignore wp_presentation::WpPresentation);
