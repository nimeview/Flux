//! What `js/flux.js` calls. JavaScript passes bytes by asking for room with
//! `flux_room` and reads text from `flux_text`. One page runs one program.

use std::cell::RefCell;

use flux_std::platform::{self, Stream};

use crate::Page;

#[derive(Default)]
struct State {
    page: Option<Page>,
    /// Bytes from JavaScript.
    room: Vec<u8>,
    /// Text for JavaScript.
    text: String,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

fn with<T>(work: impl FnOnce(&mut State) -> T) -> T {
    STATE.with(|state| work(&mut state.borrow_mut()))
}

fn with_page<T>(otherwise: T, work: impl FnOnce(&mut Page) -> T) -> T {
    with(|state| state.page.as_mut().map_or(otherwise, work))
}

/// Room for `len` bytes, until the next call.
#[no_mangle]
pub extern "C" fn flux_room(len: usize) -> *mut u8 {
    with(|state| {
        state.room = vec![0; len];
        state.room.as_mut_ptr()
    })
}

/// Loads the program in the room and starts its modules; 0 when it cannot
/// start, and then the text says why.
#[no_mangle]
pub extern "C" fn flux_load() -> i32 {
    std::panic::set_hook(Box::new(|info| {
        platform::write(Stream::Err, &format!("error: Flux itself failed: {info}\n"));
    }));
    with(|state| match Page::load(&std::mem::take(&mut state.room)) {
        Ok(page) => {
            state.page = Some(page);
            1
        }
        Err(message) => {
            state.text = message;
            0
        }
    })
}

#[no_mangle]
pub extern "C" fn flux_start() {
    with_page((), Page::start);
}

/// Milliseconds until the next timer; negative when there is none.
#[no_mangle]
pub extern "C" fn flux_next_timer_in() -> f64 {
    with_page(None, |page| page.next_timer_in()).map_or(-1.0, |wait| wait.as_secs_f64() * 1000.0)
}

#[no_mangle]
pub extern "C" fn flux_run_timers() {
    with_page((), Page::run_timers);
}

/// The element with this number was pressed.
#[no_mangle]
pub extern "C" fn flux_click(id: u32) {
    with_page((), |page| page.click(id));
}

/// The text of the field with this number is now the one in the room.
#[no_mangle]
pub extern "C" fn flux_input(id: u32) {
    let text = with(|state| std::mem::take(&mut state.room));
    with_page((), |page| page.input(id, &String::from_utf8_lossy(&text)));
}

/// Makes the changes to the page since the last call the text; 0 when there
/// are none.
#[no_mangle]
pub extern "C" fn flux_changes() -> i32 {
    let changes = with_page(String::new(), Page::take_changes);
    with(|state| state.text = changes);
    with(|state| i32::from(!state.text.is_empty()))
}

/// The exit status so far, as `flux run` would give it.
#[no_mangle]
pub extern "C" fn flux_status() -> i32 {
    with_page(1, |page| page.status())
}

/// Makes the module's values the text.
#[no_mangle]
pub extern "C" fn flux_bindings() {
    with(|state| state.text = state.page.as_ref().map(Page::bindings).unwrap_or_default());
}

#[no_mangle]
pub extern "C" fn flux_text() -> *const u8 {
    with(|state| state.text.as_ptr())
}

#[no_mangle]
pub extern "C" fn flux_text_len() -> usize {
    with(|state| state.text.len())
}

/// Why the program ended, as the text; 0 when it did not fail.
#[no_mangle]
pub extern "C" fn flux_error() -> i32 {
    with(|state| match state.page.as_ref().and_then(Page::error) {
        Some(message) => {
            state.text = message.to_string();
            1
        }
        None => 0,
    })
}

/// [`flux_driver::WEB_RUNTIME_MARK`]. Nobody calls this: it keeps the mark
/// in the file, where `flux build` looks for it.
#[no_mangle]
pub extern "C" fn flux_mark() -> *const u8 {
    flux_driver::WEB_RUNTIME_MARK.as_ptr()
}
