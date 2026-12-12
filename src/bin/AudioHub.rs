//! AudioHub — значок в трее (без консольного окна). Командная строка — audiohub-win.exe.
#![windows_subsystem = "windows"]

fn main() {
    audiohub_win::tray::run();
}
