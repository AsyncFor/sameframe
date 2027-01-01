//! `sameframe bench`: what a GPU application sees. Draws for 0.6 s, as fast
//! as the compositor asks for frames, and reports the time between frames
//! (`wl_surface.frame`) and from commit to the Windows compositor
//! (`wp_presentation`). The whole run takes under 2 s.

#[cfg(target_os = "linux")]
mod bench;
#[cfg(target_os = "linux")]
mod gpu;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    return match bench::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sameframe-bench: {error:#}");
            std::process::ExitCode::FAILURE
        }
    };
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("sameframe-bench runs inside WSL: use `sameframe bench`");
        std::process::ExitCode::FAILURE
    }
}
