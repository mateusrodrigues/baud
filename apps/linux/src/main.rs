//! `baud-gtk`: Baud's Linux app, a GTK4 and libadwaita window on the
//! shared client core and renderer.

#[cfg(target_os = "linux")]
mod app;
#[cfg(target_os = "linux")]
mod badge;
#[cfg(target_os = "linux")]
mod canvas;
#[cfg(target_os = "linux")]
mod client;
#[cfg(target_os = "linux")]
mod compose;
#[cfg(target_os = "linux")]
mod connection;
#[cfg(target_os = "linux")]
mod desktop;
#[cfg(target_os = "linux")]
mod dialogs;
#[cfg(target_os = "linux")]
mod gpu;
#[cfg(target_os = "linux")]
mod host;
#[cfg(target_os = "linux")]
mod hosts;
#[cfg(target_os = "linux")]
mod keys;
#[cfg(target_os = "linux")]
mod layout;
#[cfg(target_os = "linux")]
mod menus;
#[cfg(target_os = "linux")]
mod names;
#[cfg(target_os = "linux")]
mod notify;
#[cfg(target_os = "linux")]
mod pair;
#[cfg(target_os = "linux")]
mod panes;
#[cfg(target_os = "linux")]
mod picker;
#[cfg(target_os = "linux")]
mod prefs;
#[cfg(target_os = "linux")]
mod reader;
#[cfg(target_os = "linux")]
mod search;
#[cfg(target_os = "linux")]
mod settings;
#[cfg(target_os = "linux")]
mod sidebar;
#[cfg(target_os = "linux")]
mod terminal;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    // Here, so that mistakes are told where they were typed: the app that
    // opens the window may be another process.
    match app::parse_args(std::env::args().skip(1)) {
        Ok(Some(_)) => {}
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
    }
    let args: Vec<String> = std::env::args().collect();
    let code = app::run(&args);
    std::process::ExitCode::from(code.get())
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("baud-gtk is Baud's Linux app; it doesn't run on this platform");
    std::process::exit(1);
}
