use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs `future` to completion on this thread.
///
/// Operations over a [`BlockingStore`](super::BlockingStore) never wait, so this returns at
/// the first poll. Over an async backend it parks the thread between wakeups; that backend's
/// runtime must not need this thread to make progress.
///
/// ```
/// use rust_git::store::{MemoryStore, Store, block_on};
/// use rust_git::ObjectFormat;
///
/// let store = MemoryStore::new(ObjectFormat::Sha256);
/// assert!(block_on(store.refs())?.is_empty());
/// # Ok::<_, rust_git::Error>(())
/// ```
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    let mut context = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return output;
        }
        thread::park();
    }
}
