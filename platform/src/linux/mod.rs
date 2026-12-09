//! Linux input adapter, bound to evdev for capture (`docs/archive/tasks/daemon-todos.json`
//! E1) and uinput for injection (E2).

mod capture;
mod discovery;
mod inject_translate;
mod injector;
mod passthrough;
mod pointer;
mod screen;
mod translate;

pub use capture::LinuxInputCapture;
pub use injector::LinuxInputInjector;
pub(crate) use screen::screen_size;
