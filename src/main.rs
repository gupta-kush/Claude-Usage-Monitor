#![windows_subsystem = "windows"]

mod credentials;
mod diag;
mod native_interop;
mod poller;
mod settings;
mod theme;
mod tray;
mod window;

fn main() {
    window::run();
}
