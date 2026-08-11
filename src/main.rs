#![windows_subsystem = "windows"]

mod credentials;
mod diag;
mod native_interop;
mod poller;
mod settings;
mod tray;
mod window;

fn main() {
    window::run();
}
