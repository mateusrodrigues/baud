//! `baud-gtk`: Baud's Linux app, a GTK4 and libadwaita window on the
//! shared client core and renderer.

#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod canvas;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod gpu;
#[cfg(target_os = "linux")]
mod keys;
#[cfg(target_os = "linux")]
mod layout;
#[cfg(target_os = "linux")]
mod menus;
#[cfg(target_os = "linux")]
mod panes;
#[cfg(target_os = "linux")]
mod terminal;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    let options = match app::parse_args(std::env::args().skip(1)) {
        Ok(Some(o)) => o,
        Ok(None) => {
            let help = std::env::args().any(|a| a == "-h" || a == "--help");
            if help {
                print!("{}", app::USAGE);
            } else {
                println!("baud-gtk {}", env!("CARGO_PKG_VERSION"));
            }
            return std::process::ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("baud-gtk: {e}\n\n{}", app::USAGE);
            return std::process::ExitCode::from(2);
        }
    };
    let code = app::run(options);
    std::process::ExitCode::from(code.get())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("baud-gtk is Baud's Linux app; it doesn't run on this platform");
    std::process::exit(1);
}
