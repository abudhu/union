//! Bounded callback ownership handoff. No native/AppKit objects here.
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub struct CallbackQueue<T> {
    queue: Mutex<VecDeque<T>>,
    capacity: usize,
    closed: AtomicBool,
    pub overflow: AtomicUsize,
    pub after_close: AtomicUsize,
}
impl<T> CallbackQueue<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            capacity,
            closed: AtomicBool::new(false),
            overflow: AtomicUsize::new(0),
            after_close: AtomicUsize::new(0),
        }
    }
    pub fn push(&self, value: T) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::Acquire) {
            self.after_close.fetch_add(1, Ordering::Relaxed);
        } else if queue.len() == self.capacity {
            self.overflow.fetch_add(1, Ordering::Relaxed);
        } else {
            queue.push_back(value);
        }
        // Rejected values drop here, releasing the callback's retained image.
    }
    pub fn pop(&self) -> Option<T> {
        self.queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }
    /// Call only after native asynchronous wait + invalidation returned.
    pub fn close(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.closed.store(true, Ordering::Release);
        queue.clear();
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum PresentResult {
    Empty,
    Enqueued,
    Backpressure,
}
/// Main-thread-only pending slot; do not drop a retained image on backpressure.
pub fn present_one<T, E>(
    queue: &CallbackQueue<T>,
    pending: &mut Option<T>,
    enqueue: impl FnOnce(&T) -> Result<bool, E>,
) -> Result<PresentResult, E> {
    if pending.is_none() {
        *pending = queue.pop();
    }
    let Some(value) = pending.as_ref() else {
        return Ok(PresentResult::Empty);
    };
    if !enqueue(value)? {
        return Ok(PresentResult::Backpressure);
    }
    pending.take(); // renderer has retained its own reference; release ours.
    Ok(PresentResult::Enqueued)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    struct Owned(Arc<AtomicUsize>);
    impl Drop for Owned {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    #[test]
    fn backpressure_preserves_image_until_success_or_shutdown() {
        let releases = Arc::new(AtomicUsize::new(0));
        let queue = CallbackQueue::new(1);
        queue.push(Owned(releases.clone()));
        let mut pending = None;
        assert_eq!(
            present_one(&queue, &mut pending, |_| Ok::<_, ()>(false)),
            Ok(PresentResult::Backpressure)
        );
        assert!(pending.is_some());
        assert_eq!(releases.load(Ordering::SeqCst), 0);
        assert_eq!(
            present_one(&queue, &mut pending, |_| Ok::<_, ()>(true)),
            Ok(PresentResult::Enqueued)
        );
        assert!(pending.is_none());
        assert_eq!(releases.load(Ordering::SeqCst), 1);
        queue.push(Owned(releases.clone()));
        assert_eq!(present_one(&queue, &mut pending, |_| Err(())), Err(()));
        drop(pending);
        queue.close();
        assert_eq!(releases.load(Ordering::SeqCst), 2);
    }
    #[test]
    fn retained_value_survives_callback_and_is_released_once() {
        let releases = Arc::new(AtomicUsize::new(0));
        let q = CallbackQueue::new(1);
        q.push(Owned(releases.clone()));
        assert_eq!(releases.load(Ordering::SeqCst), 0);
        let value = q.pop().unwrap();
        q.close();
        assert_eq!(releases.load(Ordering::SeqCst), 0);
        drop(value);
        assert_eq!(releases.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn overflow_and_shutdown_release_every_owned_value() {
        let releases = Arc::new(AtomicUsize::new(0));
        let q = CallbackQueue::new(1);
        q.push(Owned(releases.clone()));
        q.push(Owned(releases.clone()));
        assert_eq!(releases.load(Ordering::SeqCst), 1);
        q.close();
        q.push(Owned(releases.clone()));
        assert_eq!(releases.load(Ordering::SeqCst), 3);
        assert_eq!(q.overflow.load(Ordering::SeqCst), 1);
        assert_eq!(q.after_close.load(Ordering::SeqCst), 1);
        assert!(q.pop().is_none());
    }
    #[test]
    fn concurrent_completion_then_quiescent_shutdown() {
        let releases = Arc::new(AtomicUsize::new(0));
        let q = Arc::new(CallbackQueue::new(4));
        let (worker_q, worker_releases) = (q.clone(), releases.clone());
        std::thread::spawn(move || {
            for _ in 0..4 {
                worker_q.push(Owned(worker_releases.clone()));
            }
        })
        .join()
        .unwrap();
        q.close();
        assert_eq!(releases.load(Ordering::SeqCst), 4);
        assert_eq!(q.after_close.load(Ordering::SeqCst), 0);
    }
}
