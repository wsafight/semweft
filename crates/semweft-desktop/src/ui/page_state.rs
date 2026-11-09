use crate::client::Cancellation;
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct PageState<T> {
    pub result: T,
    pub busy: bool,
    pub error: String,
    pub generation: u64,
    pub cancellation: Cancellation,
    seen: BTreeSet<String>,
    pending_cursor: Option<(u64, String)>,
}

impl<T> PageState<T> {
    pub fn invalidate(&mut self) {
        self.cancellation.cancel();
        self.cancellation = Cancellation::default();
        self.generation += 1;
        self.busy = false;
    }

    pub fn begin(&mut self) -> u64 {
        self.seen.clear();
        self.pending_cursor = None;
        self.start()
    }

    pub fn start(&mut self) -> u64 {
        self.invalidate();
        if self
            .pending_cursor
            .as_ref()
            .is_some_and(|(generation, _)| *generation != self.generation)
        {
            self.pending_cursor = None;
        }
        self.busy = true;
        self.error.clear();
        self.generation
    }

    fn finish_request(&mut self, generation: u64, succeeded: bool) -> bool {
        if self.generation != generation || !self.busy {
            return false;
        }
        self.busy = false;
        if let Some((cursor_generation, cursor)) = self.pending_cursor.take()
            && succeeded
            && cursor_generation == generation
        {
            self.seen.insert(cursor);
        }
        true
    }

    pub fn finish(&mut self, generation: u64) -> bool {
        self.finish_request(generation, true)
    }

    pub fn fail(&mut self, generation: u64) -> bool {
        self.finish_request(generation, false)
    }

    pub fn cancel(&mut self, message: &str) {
        self.invalidate();
        self.error = message.into();
    }

    pub fn next_cursor(&mut self, cursor: Option<String>, message: &str) -> Option<String> {
        if self.busy {
            return None;
        }
        let cursor = cursor?;
        if self.seen.contains(&cursor) {
            self.error = message.into();
            return None;
        }
        self.pending_cursor = Some((self.generation + 1, cursor.clone()));
        Some(cursor)
    }
}

impl<T: Default> PageState<T> {
    pub fn reset(&mut self) {
        self.invalidate();
        self.result = T::default();
        self.error.clear();
        self.seen.clear();
        self.pending_cursor = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_request_rejects_stale_and_duplicate_completions() {
        let mut state = PageState::<Vec<String>>::default();
        let previous = state.begin();
        let previous_cancellation = state.cancellation.clone();
        let current = state.begin();
        assert!(previous_cancellation.check().is_err());
        assert!(!state.finish(previous));
        assert!(state.busy);
        assert!(state.finish(current));
        assert!(!state.busy);
        assert!(!state.finish(current));
    }

    #[test]
    fn cancel_preserves_results_and_allows_another_request() {
        let mut state = PageState::<Vec<String>>::default();
        let generation = state.begin();
        let cancellation = state.cancellation.clone();
        state.result.push("loaded evidence".into());
        state.cancel("cancelled");
        assert!(cancellation.check().is_err());
        assert_eq!(state.result, ["loaded evidence"]);
        assert_eq!(state.error, "cancelled");
        assert!(!state.finish(generation));
        let resumed = state.start();
        assert!(state.cancellation.check().is_ok());
        assert!(state.error.is_empty());
        assert!(state.finish(resumed));
    }

    #[test]
    fn cursors_are_guarded_across_pages_and_cleared_for_new_queries() {
        let mut state = PageState::<Vec<String>>::default();
        let cursor = Some("next".into());
        let generation = state.begin();
        assert_eq!(state.next_cursor(cursor.clone(), "repeated"), None);
        assert!(state.finish(generation));
        assert_eq!(state.next_cursor(cursor.clone(), "repeated"), cursor);
        let generation = state.start();
        assert!(state.finish(generation));
        assert_eq!(state.next_cursor(cursor.clone(), "repeated"), None);
        assert_eq!(state.error, "repeated");
        let generation = state.begin();
        assert!(state.finish(generation));
        assert_eq!(state.next_cursor(cursor.clone(), "repeated"), cursor);
        assert_eq!(state.next_cursor(None, "repeated"), None);
    }

    #[test]
    fn failed_page_can_retry_its_cursor_without_forgetting_successful_pages() {
        let mut state = PageState::<Vec<String>>::default();
        let initial = state.begin();
        assert!(state.finish(initial));

        let second = Some("second".into());
        assert_eq!(state.next_cursor(second.clone(), "repeated"), second);
        let generation = state.start();
        assert!(state.finish(generation));

        let third = Some("third".into());
        assert_eq!(state.next_cursor(third.clone(), "repeated"), third);
        let generation = state.start();
        assert!(state.fail(generation));
        assert!(!state.busy);
        assert_eq!(
            state.next_cursor(second.clone(), "repeated"),
            None,
            "A failed page must not clear cursors from successful pages"
        );
        assert_eq!(
            state.next_cursor(third.clone(), "repeated"),
            third,
            "The failed page cursor should be retryable"
        );

        let generation = state.start();
        assert!(state.finish(generation));
        assert_eq!(state.next_cursor(third.clone(), "repeated"), None);
        assert_eq!(state.error, "repeated");
    }

    #[test]
    fn reset_discards_results_and_invalidates_inflight_request() {
        let mut state = PageState::<Vec<String>>::default();
        let generation = state.begin();
        let cancellation = state.cancellation.clone();
        state.result.push("old workspace".into());
        state.error = "old error".into();
        state.reset();
        assert!(cancellation.check().is_err());
        assert!(!state.finish(generation));
        assert!(!state.busy);
        assert!(state.result.is_empty());
        assert!(state.error.is_empty());
        assert!(state.cancellation.check().is_ok());
    }
}
