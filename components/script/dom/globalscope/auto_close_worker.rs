/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use crossbeam_channel::Sender;

use crate::dom::dedicatedworkerglobalscope::DedicatedWorkerControlMsg;
use crate::runtime::script_runtime::ThreadSafeJSContext;

#[derive(JSTraceable, MallocSizeOf)]
pub(crate) struct AutoCloseWorker {
    /// <https://html.spec.whatwg.org/multipage/#dom-workerglobalscope-closing>
    #[conditional_malloc_size_of]
    pub(super) closing: Arc<AtomicBool>,
    #[conditional_malloc_size_of]
    pub(super) animation_frame_provider_supported: Arc<AtomicBool>,
    /// A handle to join on the worker thread.
    #[ignore_malloc_size_of = "JoinHandle"]
    pub(super) join_handle: Option<JoinHandle<()>>,
    /// A sender of control messages.
    #[no_trace]
    pub(super) control_sender: Sender<DedicatedWorkerControlMsg>,
    /// The context to request an interrupt on the worker thread.
    #[ignore_malloc_size_of = "mozjs"]
    #[no_trace]
    pub(super) context: ThreadSafeJSContext,
}

impl Drop for AutoCloseWorker {
    /// <https://html.spec.whatwg.org/multipage/#terminate-a-worker>
    fn drop(&mut self) {
        // Step 1. Set the worker's `WorkerGlobalScope` object's closing flag to true.
        self.closing.store(true, Ordering::SeqCst);

        if self
            .control_sender
            .send(DedicatedWorkerControlMsg::Exit)
            .is_err()
        {
            warn!("Couldn't send an exit message to a dedicated worker.");
        }

        self.context.request_interrupt_callback();

        // Step 2. If there are any tasks queued in the `WorkerGlobalScope` object's relevant agent's event loop's task queues, discard them without processing them.
        // Step 3. Abort the script currently running in the worker.
        // Step 4. If the worker's WorkerGlobalScope object is actually a DedicatedWorkerGlobalScope object (i.e. the worker is a dedicated worker), then empty the port message queue of the port that the worker's implicit port is entangled with.
        // TODO Steps 2-4.
        if self
            .join_handle
            .take()
            .expect("No handle to join on worker.")
            .join()
            .is_err()
        {
            warn!("Failed to join on dedicated worker thread.");
        }
    }
}

/// LN-C183: A slot owning at most one worker, shared between the `GlobalScope` that spawned it
/// and the `DedicatedWorkerRegistry` of the thread that owns the worker's child `Runtime`.
///
/// Sharing matters because the `GlobalScope`'s own list is not enough to bound the worker's
/// lifetime: a `Window` can leave that list (by being replaced in the document collection, or by
/// being reachable only through a `WindowProxy`) while its `AutoCloseWorker` is still alive, and
/// the worker would then only be closed by a GC that runs after the `Runtime` has been dropped.
pub(crate) struct SharedWorkerSlot<T>(Rc<RefCell<Option<T>>>);

impl<T> SharedWorkerSlot<T> {
    pub(crate) fn new(worker: T) -> Self {
        Self(Rc::new(RefCell::new(Some(worker))))
    }

    /// Close the contained worker, if any.
    ///
    /// The borrow ends before the worker is dropped, because dropping one joins its thread,
    /// which can outlive the borrow of the slot the worker is reached through.
    pub(crate) fn take_and_close(&self) {
        // Bind before dropping: the `RefMut` temporary is released at the end of this statement,
        // so the worker's `Drop` (which joins its thread) runs without holding the borrow.
        let worker = self.0.borrow_mut().take();
        drop(worker);
    }

    /// Is a worker still owned by this slot?
    pub(crate) fn is_alive(&self) -> bool {
        self.0.borrow().is_some()
    }

    /// Run `f` on the contained worker, if any.
    pub(crate) fn with_worker(&self, f: impl FnOnce(&T)) {
        if let Some(worker) = self.0.borrow().as_ref() {
            f(worker);
        }
    }
}

impl<T> Clone for SharedWorkerSlot<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

/// LN-C183: Every dedicated worker spawned from a thread's `Runtime`, owned by that thread.
///
/// Draining the registry closes each worker and joins its thread, which frees the worker's child
/// `Runtime` before the parent `Runtime` is dropped.
pub(crate) struct WorkerRegistry<T>(RefCell<Vec<SharedWorkerSlot<T>>>);

impl<T> WorkerRegistry<T> {
    #[expect(
        clippy::new_without_default,
        reason = "An empty registry is the only initial state."
    )]
    pub(crate) fn new() -> Self {
        Self(RefCell::new(Vec::new()))
    }

    /// Take ownership of a worker, dropping any slots whose workers are already closed.
    pub(crate) fn register(&self, worker: SharedWorkerSlot<T>) {
        self.prune();
        self.0.borrow_mut().push(worker);
    }

    /// Drop the slots of workers that have already been closed.
    pub(crate) fn prune(&self) {
        self.0.borrow_mut().retain(|slot| slot.is_alive());
    }

    /// Close every registered worker.
    ///
    /// The `Vec` is taken before closing, so that no borrow of the registry is held while a
    /// worker's thread is joined.
    pub(crate) fn drain(&self) {
        let slots = std::mem::take(&mut *self.0.borrow_mut());
        for slot in slots {
            slot.take_and_close();
        }
    }
}

impl<T> Drop for WorkerRegistry<T> {
    /// LN-C183: Closing the registered workers here is what makes a live child at `Runtime` drop
    /// impossible: the registry is declared before the `Runtime` it owns children of, so it is
    /// dropped first.
    fn drop(&mut self) {
        self.drain();
    }
}

pub(crate) type SharedAutoCloseWorker = SharedWorkerSlot<AutoCloseWorker>;
pub(crate) type DedicatedWorkerRegistry = WorkerRegistry<AutoCloseWorker>;

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::thread;

    use crossbeam_channel::unbounded;

    use super::*;

    /// Mirrors the shape of [`AutoCloseWorker`], but is pure Rust so that tests can use a real
    /// worker thread instead of a `ThreadSafeJSContext`.
    struct TestWorker {
        closing: Arc<AtomicBool>,
        control_sender: Sender<()>,
        join_handle: Option<JoinHandle<()>>,
        drops: Arc<AtomicUsize>,
    }

    impl Drop for TestWorker {
        fn drop(&mut self) {
            self.closing.store(true, Ordering::SeqCst);
            let _ = self.control_sender.send(());
            self.drops.fetch_add(1, Ordering::SeqCst);
            if let Some(handle) = self.join_handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Spawn a real thread that waits for its `control_sender` to be dropped or signalled,
    /// and return the slot owning it together with the handles the test observes.
    fn test_slot() -> (SharedWorkerSlot<TestWorker>, Arc<AtomicBool>, Arc<AtomicUsize>) {
        let (control_sender, control_receiver) = unbounded();
        let closing = Arc::new(AtomicBool::new(false));
        let drops = Arc::new(AtomicUsize::new(0));
        let join_handle = thread::spawn(move || {
            let _ = control_receiver.recv();
        });
        let slot = SharedWorkerSlot::new(TestWorker {
            closing: closing.clone(),
            control_sender,
            join_handle: Some(join_handle),
            drops: drops.clone(),
        });
        (slot, closing, drops)
    }

    #[test]
    fn take_and_close_is_idempotent_across_shared_clones() {
        let (slot, closing, drops) = test_slot();
        let shared = slot.clone();

        assert!(slot.is_alive());
        assert!(!closing.load(Ordering::SeqCst));

        slot.take_and_close();

        // The worker was dropped, which set its closing flag and joined its thread.
        assert!(!slot.is_alive());
        assert!(closing.load(Ordering::SeqCst));
        assert_eq!(drops.load(Ordering::SeqCst), 1);

        // A second close through another clone is a no-op, and does not join or drop again.
        shared.take_and_close();

        assert!(!shared.is_alive());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn with_worker_only_runs_on_a_live_worker() {
        let (slot, _, _) = test_slot();
        let mut seen = false;
        slot.with_worker(|_| seen = true);
        assert!(seen);

        slot.take_and_close();
        let mut seen_after_close = true;
        slot.with_worker(|_| seen_after_close = false);
        assert!(seen_after_close);
    }

    #[test]
    fn registry_drop_closes_a_worker_whose_global_scope_clone_is_never_closed() {
        let (slot, closing, drops) = test_slot();
        // Stands in for the `GlobalScope`'s list, which is never drained here.
        let global_scope_slot = slot.clone();
        let registry = WorkerRegistry::<TestWorker>::new();
        registry.register(slot);

        drop(registry);

        // The shared slot is closed, so the `GlobalScope` can no longer reach the worker,
        // and its thread has been joined.
        assert!(!global_scope_slot.is_alive());
        assert!(closing.load(Ordering::SeqCst));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn registry_prune_removes_closed_slots_and_keeps_live_ones() {
        let (closed_slot, _, _) = test_slot();
        let (live_slot, _, _) = test_slot();
        let registry = WorkerRegistry::<TestWorker>::new();
        registry.register(closed_slot.clone());
        registry.register(live_slot.clone());
        assert_eq!(registry.0.borrow().len(), 2);

        closed_slot.take_and_close();
        registry.prune();
        assert_eq!(registry.0.borrow().len(), 1);
        assert!(live_slot.is_alive());

        // Registering also prunes, so the closed slot never accumulates.
        let (another_slot, _, _) = test_slot();
        registry.register(another_slot.clone());
        assert_eq!(registry.0.borrow().len(), 2);

        registry.drain();
        assert!(!live_slot.is_alive());
        assert!(!another_slot.is_alive());
    }
}