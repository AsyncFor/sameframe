//! `sameframe bench`: what a GPU application sees. Draws for 0.6 s and reports
//! the time between frames and from commit to the Windows compositor
//! (`wp_presentation`). Paced by `wl_surface.frame`, or as fast as it can with
//! `--uncapped`. The whole run takes under 2 s.

#[cfg(target_os = "linux")]
mod bench;
#[cfg(target_os = "linux")]
mod gpu;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    {
        let mut mode = bench::Mode::default();
        for argument in std::env::args().skip(1) {
            match argument.as_str() {
                "--uncapped" => mode.uncapped = true,
                "--fullscreen" => mode.fullscreen = true,
                _ => {
                    eprintln!("usage: sameframe bench [--uncapped] [--fullscreen]");
                    return std::process::ExitCode::from(2);
                }
            }
        }
        match bench::run(mode) {
            Ok(()) => std::process::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("sameframe-bench: {error:#}");
                std::process::ExitCode::FAILURE
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("sameframe-bench runs inside WSL: use `sameframe bench`");
        std::process::ExitCode::FAILURE
    }
}
