//! One clock across traversal, both Grep backends and result preparation.
use super::hashline::ToolError;
use crate::tool_budget::ToolPermit;
use serde_json::json;
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(15);
const WRITE_GRACE: Duration = Duration::from_secs(1);

/// Only the async waiter owns this guard. Cancellation is a request, not a
/// release: the blocking body still owns the permit until cleanup completes.
pub(super) struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub(super) struct SearchBudget {
    started: Instant,
    cancelled: Arc<AtomicBool>,
    permit: Option<Arc<ToolPermit>>,
    next_yield_check: Cell<Duration>,
}

impl SearchBudget {
    pub(super) fn new(permit: Option<Arc<ToolPermit>>) -> (CancelOnDrop, Self) {
        let cancelled = Arc::new(AtomicBool::new(false));
        let budget = Self {
            started: Instant::now(),
            cancelled: cancelled.clone(),
            permit,
            next_yield_check: Cell::new(WRITE_GRACE),
        };
        (CancelOnDrop(cancelled), budget)
    }

    pub(super) fn check(&self) -> Result<(), ToolError> {
        let elapsed = self.started.elapsed();
        if self.cancelled.load(Ordering::Acquire) {
            return Err(ToolError::new("TOOL_ABORTED", "Search cancelled"));
        }
        if elapsed >= DEADLINE {
            return Err(stopped("Search reached its 15s deadline"));
        }
        // The permit consults the live scheduler queue under its lock.
        // Don't acquire it once per line on a busy fallback scan.
        if elapsed >= self.next_yield_check.get() {
            self.next_yield_check
                .set(elapsed + Duration::from_millis(10));
            if self
                .permit
                .as_ref()
                .is_some_and(|permit| permit.search_yield_requested())
            {
                return Err(stopped("Search yielded to a conflicting write"));
            }
        }
        Ok(())
    }
}

pub(super) fn stopped(reason: &str) -> ToolError {
    ToolError::new(
        "TOOL_FAILED",
        format!("{reason}; retry with a narrower path or pattern"),
    )
    .with_extra(json!({ "truncated": true, "retryable": true }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{tool_glob, ContainedRoots, LineReader};

    #[test]
    fn expired_glob_is_not_reported_as_an_empty_search() {
        let dir = tempfile::tempdir().unwrap();
        let (_guard, mut budget) = SearchBudget::new(None);
        budget.started -= DEADLINE;
        let err = tool_glob(
            Some(dir.path()),
            &ContainedRoots::new(),
            &json!({"pattern": "**/*"}),
            false,
            &budget,
        )
        .unwrap_err();
        assert!(err.message.contains("deadline"));
        assert_eq!(err.extra["truncated"], true);
    }

    #[test]
    fn cancelled_fallback_stops_before_consuming_an_unterminated_line() {
        let (guard, budget) = SearchBudget::new(None);
        let mut reader = LineReader {
            reader: &b"no newline"[..],
        };
        drop(guard);
        assert!(matches!(reader.next_line(4, &budget), Err(e) if e.code == "TOOL_ABORTED"));
        assert_eq!(reader.reader, b"no newline");
    }
}
