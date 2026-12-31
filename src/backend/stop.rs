//! The caller's request to stop, asked by the backends.

use std::fmt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::{BackendResult, OutOfMemory};

/// A stop check supplied by the caller. The default one never stops.
///
/// Backends ask it before they do work, so that everything built on them can
/// be stopped. They report a stop as [`OutOfMemory`], which every caller
/// already passes on; [`Stop::has_fired`] tells the two apart.
#[derive(Clone, Default)]
pub struct Stop(Option<Arc<Check>>);

/// A stop check and its answer so far.
struct Check {
    /// Whether to stop now. Unwind safe by assertion: no invariant of this
    /// crate depends on what the check does.
    ask: AssertUnwindSafe<Box<dyn Fn() -> bool + Send + Sync>>,
    /// Whether `ask` ever said yes. From then on it is not asked again.
    fired: AtomicBool,
}

impl Stop {
    /// Stops as soon as `ask` returns `true`.
    #[must_use]
    pub fn when(ask: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(Check {
            ask: AssertUnwindSafe(Box::new(ask)),
            fired: AtomicBool::new(false),
        })))
    }

    /// Asks whether to go on.
    ///
    /// # Errors
    ///
    /// [`OutOfMemory`] when the caller wants to stop, now or earlier.
    pub fn check(&self) -> BackendResult<()> {
        let Some(check) = &self.0 else {
            return Ok(());
        };

        if check.fired.load(Ordering::Relaxed) || (check.ask.0)() {
            check.fired.store(true, Ordering::Relaxed);
            return Err(OutOfMemory);
        }

        Ok(())
    }

    /// Whether the caller has asked to stop.
    pub fn has_fired(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|check| check.fired.load(Ordering::Relaxed))
    }
}

impl fmt::Debug for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Stop").field(&self.has_fired()).finish()
    }
}
