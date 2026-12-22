//! Owner-return lifetime of borrowed GPU frames.
use std::sync::Arc;

/// Dropping the last lease queues a return to the engine owner. It never calls
/// a native WebCore function on the UI or renderer thread.
pub(crate) struct FrameLease {
    pub token: u64,
    release: Arc<dyn Fn(u64) + Send + Sync>,
}
impl FrameLease {
    pub(crate) fn new(token: u64, release: Arc<dyn Fn(u64) + Send + Sync>) -> Arc<Self> {
        Arc::new(Self { token, release })
    }
}
impl Drop for FrameLease {
    fn drop(&mut self) {
        (self.release)(self.token);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    fn lease(token: u64, returned: &Arc<Mutex<Vec<u64>>>) -> Arc<FrameLease> {
        let returned = Arc::clone(returned);
        FrameLease::new(token, Arc::new(move |id| returned.lock().unwrap().push(id)))
    }
    #[test]
    fn cloning_a_frame_lease_cannot_return_storage_while_another_owner_uses_it() {
        let returned = Arc::new(Mutex::new(Vec::new()));
        let frame = lease(51, &returned);
        let display = Arc::clone(&frame);
        drop(frame);
        assert!(returned.lock().unwrap().is_empty());
        drop(display);
        assert_eq!(*returned.lock().unwrap(), [51]);
    }
}
