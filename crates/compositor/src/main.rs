//! Linux side of sameframe: a Wayland compositor that renders into textures shared
//! with the Windows host.

#[cfg(target_os = "linux")]
mod buffers;
#[cfg(target_os = "linux")]
mod claim;
#[cfg(target_os = "linux")]
mod cursor;
#[cfg(target_os = "linux")]
mod doctor;
#[cfg(target_os = "linux")]
mod fence;
#[cfg(target_os = "linux")]
mod gfx;
#[cfg(target_os = "linux")]
mod handlers;
#[cfg(target_os = "linux")]
mod input;
#[cfg(target_os = "linux")]
mod messages;
#[cfg(target_os = "linux")]
mod net;
#[cfg(target_os = "linux")]
mod render;
#[cfg(target_os = "linux")]
mod start;
#[cfg(target_os = "linux")]
mod state;
#[cfg(target_os = "linux")]
mod sync;
#[cfg(target_os = "linux")]
mod window;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .finish()
        .with(
            tracing_subscriber::filter::Targets::new()
                .with_default(tracing::Level::WARN)
                .with_target("sameframe_compositor", tracing::Level::INFO),
        )
        .init();
    match start::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sameframe-compositor: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("sameframe-compositor runs inside WSL");
    std::process::exit(1);
}
