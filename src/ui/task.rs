use std::cell::{Cell, RefCell};
use std::future::Future;
use std::rc::{Rc, Weak};

use adw::glib;
use tokio::task::AbortHandle;

use crate::api::{Api, Session};
use crate::ui::runtime;

struct SlotInner {
    generation: Cell<u64>,
    handle: RefCell<Option<AbortHandle>>,
}

impl SlotInner {
    fn new() -> Self {
        Self {
            generation: Cell::new(0),
            handle: RefCell::new(None),
        }
    }

    fn cancel(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        if let Some(handle) = self.handle.borrow_mut().take() {
            handle.abort();
        }
    }
}

impl Drop for SlotInner {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Owns a single replaceable async task on the GTK main thread.
///
/// Starting a new task or dropping/cancelling the slot aborts any previous
/// in-flight Tokio task and invalidates its `TaskGuard`.
pub struct TaskSlot {
    inner: Rc<SlotInner>,
}

impl TaskSlot {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(SlotInner::new()),
        }
    }

    /// Cancel any active task and advance the local generation.
    pub fn cancel(&self) {
        self.inner.cancel();
    }

    /// Begin a new request generation bound to `api`'s current session snapshot.
    pub fn begin(&self, api: &Api) -> TaskGuard {
        self.inner.cancel();
        let request_generation = self.inner.generation.get();
        let (session, session_generation) = api.snapshot_with_generation();
        TaskGuard {
            slot: Rc::downgrade(&self.inner),
            group: None,
            api: api.clone(),
            session,
            request_generation,
            session_generation,
        }
    }

    /// Track an `AbortHandle` for the active generation so it is aborted when
    /// superseded or cancelled.
    pub fn track(&self, handle: AbortHandle) {
        if let Some(prev) = self.inner.handle.borrow_mut().replace(handle) {
            prev.abort();
        }
    }

    /// Replace any previous task in this slot, run `make_fut` on Tokio, and
    /// deliver its result to `on_complete` on the GTK main thread only if both
    /// the slot generation and `api.generation()` remain current.
    pub fn spawn_with<T, Fut, MakeFut, OnComplete>(
        &self,
        api: &Api,
        make_fut: MakeFut,
        on_complete: OnComplete,
    ) where
        T: Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        MakeFut: FnOnce(Api, Session, u64) -> Fut,
        OnComplete: FnOnce(TaskGuard, T) + 'static,
    {
        let guard = self.begin(api);
        let fut = make_fut(api.clone(), guard.session.clone(), guard.session_generation);
        let (tx, rx) = async_channel::bounded(1);
        let handle = runtime().spawn(async move {
            let result = fut.await;
            let _ = tx.send(result).await;
        });
        self.track(handle.abort_handle());
        glib::spawn_future_local(async move {
            let Ok(result) = rx.recv().await else {
                return;
            };
            if guard.is_current() {
                on_complete(guard, result);
            }
        });
    }

    /// Convenience wrapper around `spawn_with` for closures that only need a
    /// pre-built future.
    pub fn spawn<T, Fut, OnComplete>(&self, api: &Api, fut: Fut, on_complete: OnComplete)
    where
        T: Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        OnComplete: FnOnce(T) + 'static,
    {
        self.spawn_with(api, |_, _, _| fut, move |_, result| on_complete(result));
    }
}

impl Default for TaskSlot {
    fn default() -> Self {
        Self::new()
    }
}

struct GroupInner {
    generation: Cell<u64>,
    handles: RefCell<Vec<AbortHandle>>,
}

impl GroupInner {
    fn new() -> Self {
        Self {
            generation: Cell::new(0),
            handles: RefCell::new(Vec::new()),
        }
    }

    fn clear(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        for handle in self.handles.borrow_mut().drain(..) {
            handle.abort();
        }
    }
}

impl Drop for GroupInner {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Coordinates a dynamic set of concurrent async tasks (e.g. home shelves)
/// that share one cancellation/generation boundary.
pub struct TaskGroup {
    inner: Rc<GroupInner>,
}

#[derive(Clone)]
pub struct TaskGroupWeak {
    inner: Weak<GroupInner>,
}

impl TaskGroup {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(GroupInner::new()),
        }
    }

    pub fn downgrade(&self) -> TaskGroupWeak {
        TaskGroupWeak {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn clear(&self) {
        self.inner.clear();
    }

    pub fn spawn_with<T, Fut, MakeFut, OnComplete>(
        &self,
        api: &Api,
        make_fut: MakeFut,
        on_complete: OnComplete,
    ) where
        T: Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        MakeFut: FnOnce(Api, Session, u64) -> Fut,
        OnComplete: FnOnce(TaskGuard, T) + 'static,
    {
        spawn_in_group(&self.inner, api, make_fut, on_complete);
    }
}

impl Default for TaskGroup {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskGroupWeak {
    pub fn begin(&self, api: &Api) -> Option<TaskGuard> {
        let inner = self.inner.upgrade()?;
        let (session, session_generation) = api.snapshot_with_generation();
        Some(TaskGuard {
            slot: Weak::new(),
            group: Some(Rc::downgrade(&inner)),
            api: api.clone(),
            session,
            request_generation: inner.generation.get(),
            session_generation,
        })
    }

    pub fn track(&self, handle: AbortHandle) {
        if let Some(inner) = self.inner.upgrade() {
            inner.handles.borrow_mut().push(handle);
        } else {
            handle.abort();
        }
    }

    pub fn spawn_with<T, Fut, MakeFut, OnComplete>(
        &self,
        api: &Api,
        make_fut: MakeFut,
        on_complete: OnComplete,
    ) where
        T: Send + 'static,
        Fut: Future<Output = T> + Send + 'static,
        MakeFut: FnOnce(Api, Session, u64) -> Fut,
        OnComplete: FnOnce(TaskGuard, T) + 'static,
    {
        let Some(inner) = self.inner.upgrade() else {
            return;
        };
        spawn_in_group(&inner, api, make_fut, on_complete);
    }
}

fn spawn_in_group<T, Fut, MakeFut, OnComplete>(
    inner: &Rc<GroupInner>,
    api: &Api,
    make_fut: MakeFut,
    on_complete: OnComplete,
) where
    T: Send + 'static,
    Fut: Future<Output = T> + Send + 'static,
    MakeFut: FnOnce(Api, Session, u64) -> Fut,
    OnComplete: FnOnce(TaskGuard, T) + 'static,
{
    let request_generation = inner.generation.get();
    let (session, session_generation) = api.snapshot_with_generation();
    let guard = TaskGuard {
        slot: Weak::new(),
        group: Some(Rc::downgrade(inner)),
        api: api.clone(),
        session: session.clone(),
        request_generation,
        session_generation,
    };
    let fut = make_fut(api.clone(), session, session_generation);
    let (tx, rx) = async_channel::bounded(1);
    let handle = runtime().spawn(async move {
        let result = fut.await;
        let _ = tx.send(result).await;
    });
    inner.handles.borrow_mut().push(handle.abort_handle());
    glib::spawn_future_local(async move {
        let Ok(result) = rx.recv().await else {
            return;
        };
        if guard.is_current() {
            on_complete(guard, result);
        }
    });
}

/// Validity token capturing a slot/group generation and an `Api` session
/// snapshot + generation.
#[derive(Clone)]
pub struct TaskGuard {
    slot: Weak<SlotInner>,
    group: Option<Weak<GroupInner>>,
    api: Api,
    session: Session,
    request_generation: u64,
    session_generation: u64,
}

impl TaskGuard {
    pub fn is_current(&self) -> bool {
        if self.api.generation() != self.session_generation {
            return false;
        }
        if let Some(group) = &self.group {
            return group
                .upgrade()
                .is_some_and(|inner| inner.generation.get() == self.request_generation);
        }
        self.slot
            .upgrade()
            .is_some_and(|inner| inner.generation.get() == self.request_generation)
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn session_generation(&self) -> u64 {
        self.session_generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Client;

    #[test]
    fn task_guard_rejects_cancelled_and_session_switched_work() {
        let (api, _) = Api::new(Client::new("http://127.0.0.1:1", "test".into()));
        let slot = TaskSlot::new();

        let first = slot.begin(&api);
        assert!(first.is_current());

        let second = slot.begin(&api);
        assert!(!first.is_current());
        assert!(second.is_current());

        let mut next_session = api.snapshot();
        next_session.user_id = Some("user-2".into());
        api.set_session(next_session);
        assert!(!second.is_current());

        let third = slot.begin(&api);
        assert!(third.is_current());
        slot.cancel();
        assert!(!third.is_current());
    }

    #[test]
    fn dropping_slot_or_group_invalidates_guards() {
        let (api, _) = Api::new(Client::new("http://127.0.0.1:1", "test".into()));
        let slot = TaskSlot::new();
        let guard = slot.begin(&api);
        assert!(guard.is_current());
        drop(slot);
        assert!(!guard.is_current());

        let group = TaskGroup::new();
        let weak = group.downgrade();
        let inner = weak.inner.upgrade().unwrap();
        let group_guard = TaskGuard {
            slot: Weak::new(),
            group: Some(Rc::downgrade(&inner)),
            api,
            session: Session {
                base_url: String::new(),
                token: None,
                user_id: None,
                server_id: None,
                server_name: None,
                device_id: String::new(),
            },
            request_generation: inner.generation.get(),
            session_generation: 0,
        };
        drop(inner);
        assert!(group_guard.is_current());
        group.clear();
        assert!(!group_guard.is_current());
    }
}
