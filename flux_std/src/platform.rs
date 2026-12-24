//! What the library needs from the platform: the clocks and the output.
//! On `wasm32` JavaScript gives them, as `flux_web/js/flux.js` does.

pub use imp::{since_start, unix_ms, write};

/// Where [`write`] writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::io::Write;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    /// Milliseconds since 1970-01-01 UTC.
    pub fn unix_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64)
    }

    /// The time since some moment before the first call. It never goes back.
    pub fn since_start() -> Duration {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed()
    }

    /// `print!` panics when the reader has gone away (`flux run app.fl |
    /// head`); here a closed stream just drops the output.
    pub fn write(stream: super::Stream, text: &str) {
        let _ = match stream {
            super::Stream::Out => std::io::stdout().write_all(text.as_bytes()),
            super::Stream::Err => std::io::stderr().write_all(text.as_bytes()),
        };
    }
}

#[cfg(target_arch = "wasm32")]
mod imp {
    use std::time::Duration;

    mod js {
        #[link(wasm_import_module = "flux")]
        extern "C" {
            pub fn unix_ms() -> f64;
            pub fn since_start_ms() -> f64;
            pub fn write(to_err: i32, text: *const u8, len: usize);
        }
    }

    pub fn unix_ms() -> i64 {
        // SAFETY: takes and changes nothing.
        unsafe { js::unix_ms() as i64 }
    }

    pub fn since_start() -> Duration {
        // SAFETY: takes and changes nothing.
        let ms = unsafe { js::since_start_ms() };
        Duration::try_from_secs_f64(ms / 1000.0).unwrap_or_default()
    }

    pub fn write(stream: super::Stream, text: &str) {
        let to_err = i32::from(stream == super::Stream::Err);
        // SAFETY: JavaScript reads `len` bytes of the text during the call.
        unsafe { js::write(to_err, text.as_ptr(), text.len()) }
    }
}
