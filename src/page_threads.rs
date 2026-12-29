//! Process lifetime for resident page threads. Navigation cancels actors
//! asynchronously; process exit must also join them before native drivers run
//! their exit handlers. HTML #discard-a-document / #abort-a-document retain
//! cleanup on the owning agent; EGL 1.5 §3.7.2 releases its context there.

use std::sync::{Arc, Mutex, Weak};
use std::thread::{Builder, JoinHandle};

#[derive(Default)]
struct State {
    stopping: bool,
    threads: Vec<PageThread>,
}

struct PageThread {
    thread: JoinHandle<()>,
    interrupt: Arc<trust_js::RuntimeInterrupt>,
    /// A spare page engine has no document yet; its claim attaches one.
    cache: Weak<crate::http::PageCache>,
}

#[derive(Default)]
struct PageThreads(Mutex<State>);

impl PageThreads {
    fn spawn(
        &self,
        builder: Builder,
        interrupt: Arc<trust_js::RuntimeInterrupt>,
        cache: Option<&Arc<crate::http::PageCache>>,
        task: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<()> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.stopping {
            return Err(std::io::ErrorKind::Interrupted.into());
        }
        // Finished actors must not accumulate handles or retain page caches
        // across navigation. The lock also closes the spawn/shutdown race.
        let mut index = 0;
        while index < state.threads.len() {
            if state.threads[index].thread.is_finished() {
                // is_finished can precede native thread-local destruction;
                // join that last cleanup instead of detaching the handle.
                let entry = state.threads.swap_remove(index);
                let _ = entry.thread.join();
            } else {
                index += 1;
            }
        }
        let thread = builder.spawn(task)?;
        state.threads.push(PageThread {
            thread,
            interrupt,
            cache: cache.map_or_else(Weak::new, Arc::downgrade),
        });
        Ok(())
    }

    /// Give the thread that owns `interrupt` the page cache that shutdown
    /// must cancel alongside it.
    fn attach_cache(
        &self,
        interrupt: &Arc<trust_js::RuntimeInterrupt>,
        cache: &Arc<crate::http::PageCache>,
    ) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = state
            .threads
            .iter_mut()
            .find(|entry| Arc::ptr_eq(&entry.interrupt, interrupt))
        {
            entry.cache = Arc::downgrade(cache);
        }
        // A claim racing shutdown finds its entry already taken; shutdown
        // has cancelled the shared interrupt, so the actor exits regardless.
    }

    /// Whether a page thread is still running.
    fn running(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state
            .threads
            .iter()
            .any(|entry| !entry.thread.is_finished())
    }

    /// A live-site test can finish while the page is still destroying
    /// WebGL contexts on its own thread. Wait for that one actor without
    /// stopping the registry or interrupting other tests.
    #[cfg(test)]
    fn join_test_page(&self, interrupt: &Arc<trust_js::RuntimeInterrupt>) {
        let entry = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            let Some(index) = state
                .threads
                .iter()
                .position(|entry| Arc::ptr_eq(&entry.interrupt, interrupt))
            else {
                // A later spawn can already have joined the finished actor.
                return;
            };
            state.threads.swap_remove(index)
        };
        entry.interrupt.cancel();
        if let Some(cache) = entry.cache.upgrade() {
            cache.cancel();
        }
        if let Err(panic) = entry.thread.join()
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }

    fn shutdown(&self) {
        let threads = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            state.stopping = true;
            std::mem::take(&mut state.threads)
        };
        for entry in &threads {
            entry.interrupt.cancel();
            if let Some(cache) = entry.cache.upgrade() {
                cache.cancel();
            }
        }
        for entry in threads {
            // A page panic remains contained. Join still guarantees that its
            // stack and native context have finished unwinding before exit.
            let _ = entry.thread.join();
        }
    }
}

static THREADS: PageThreads = PageThreads(Mutex::new(State {
    stopping: false,
    threads: Vec::new(),
}));

pub(crate) fn spawn(
    builder: Builder,
    interrupt: Arc<trust_js::RuntimeInterrupt>,
    cache: Option<&Arc<crate::http::PageCache>>,
    task: impl FnOnce() + Send + 'static,
) -> std::io::Result<()> {
    THREADS.spawn(builder, interrupt, cache, task)
}

pub(crate) fn attach_cache(
    interrupt: &Arc<trust_js::RuntimeInterrupt>,
    cache: &Arc<crate::http::PageCache>,
) {
    THREADS.attach_cache(interrupt, cache);
}

pub(crate) fn shutdown() {
    THREADS.shutdown();
}

pub(crate) fn running() -> bool {
    THREADS.running()
}

#[cfg(test)]
pub(crate) struct TestPageCleanup(pub(crate) Arc<trust_js::RuntimeInterrupt>);

#[cfg(test)]
impl Drop for TestPageCleanup {
    fn drop(&mut self) {
        THREADS.join_test_page(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn page_thread_shutdown_waits_for_cleanup_and_prevents_new_actors() {
        struct Cleanup(Arc<AtomicBool>);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let threads = Arc::new(PageThreads::default());
        let cleaned = Arc::new(AtomicBool::new(false));
        let cleanup = Cleanup(cleaned.clone());
        let cache = Arc::new(crate::http::PageCache::default());
        let interrupt = Arc::new(trust_js::RuntimeInterrupt::default());
        let (release, wait) = mpsc::channel();
        threads
            .spawn(Builder::new(), interrupt.clone(), Some(&cache), move || {
                let _cleanup = cleanup;
                let _ = wait.recv();
            })
            .unwrap();
        let (done, completion) = mpsc::channel();
        let owner = threads.clone();
        let shutdown = std::thread::spawn(move || {
            owner.shutdown();
            done.send(()).unwrap();
        });
        assert!(completion.recv_timeout(Duration::from_millis(20)).is_err());
        release.send(()).unwrap();
        completion.recv_timeout(Duration::from_secs(5)).unwrap();
        shutdown.join().unwrap();
        assert!(cleaned.load(Ordering::Acquire));
        assert_eq!(
            interrupt.current_reason(),
            Some(trust_js::InterruptReason::Cancelled)
        );
        assert_eq!(
            threads
                .spawn(Builder::new(), interrupt, Some(&cache), || panic!(
                    "late actor"
                ))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::Interrupted
        );
        threads.shutdown();
    }

    #[test]
    fn test_page_cleanup_joins_only_the_requested_actor() {
        let threads = PageThreads::default();
        let other = Arc::new(trust_js::RuntimeInterrupt::default());
        let (release, wait) = mpsc::channel::<()>();
        threads
            .spawn(Builder::new(), other.clone(), None, move || {
                let _ = wait.recv_timeout(Duration::from_secs(5));
            })
            .unwrap();
        let page = Arc::new(trust_js::RuntimeInterrupt::default());
        let actor = page.clone();
        let (done, finished) = mpsc::channel();
        threads
            .spawn(Builder::new(), page.clone(), None, move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while actor.current_reason().is_none() {
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(1));
                }
                done.send(()).unwrap();
            })
            .unwrap();
        threads.join_test_page(&page);
        finished.try_recv().expect("the page finished its cleanup");
        assert_eq!(other.current_reason(), None);
        assert!(threads.running());
        threads.spawn(Builder::new(), page, None, || {}).unwrap();
        drop(release);
        threads.shutdown();
    }

    #[test]
    fn a_spare_thread_receives_its_documents_cache_when_claimed() {
        let threads = PageThreads::default();
        let interrupt = Arc::new(trust_js::RuntimeInterrupt::default());
        let (release, wait) = mpsc::channel::<()>();
        threads
            .spawn(Builder::new(), interrupt.clone(), None, move || {
                let _ = wait.recv();
            })
            .unwrap();
        let cached = |threads: &PageThreads| {
            let state = threads.0.lock().unwrap();
            state.threads[0].cache.upgrade()
        };
        assert!(cached(&threads).is_none());
        let cache = Arc::new(crate::http::PageCache::default());
        threads.attach_cache(&interrupt, &cache);
        assert!(cached(&threads).is_some_and(|attached| Arc::ptr_eq(&attached, &cache)));
        drop(release);
        threads.shutdown();
    }
}
