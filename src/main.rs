#![windows_subsystem = "windows"]

mod credentials;
mod poller;
mod settings;
mod tray;
mod window;

fn main() {
    window::run();
}
