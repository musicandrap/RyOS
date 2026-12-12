//! 异步运行时相关的辅助工具
//!
// ★[借鉴·Chronix] 下 13 行沿用自 Chronix:os/src/utils/async_utils.rs

#![allow(missing_docs)]
extern crate alloc;

use alloc::{boxed::Box, sync::Arc, task::Wake, vec::Vec};
use core::{
    future::Future,
    ops::{Deref, DerefMut},
    pin::Pin,
    task::{ready, Context, Poll, Waker},
};
use log::info;

/// 获取当前 future 所对应的 waker。
#[inline(always)]
pub async fn get_waker() -> Waker {
    GrabWaker.await
}

struct GrabWaker;

impl Future for GrabWaker {
    type Output = Waker;
    #[inline(always)]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Poll::Ready(cx.waker().clone())
    }
}

/// 一个包装器，使内部数据结构可以在线程之间传递
pub struct ForceSend<T>(pub T);

impl<T> ForceSend<T> {
    pub fn new(data: T) -> Self {
        ForceSend(data)
    }
}

unsafe impl<T> Send for ForceSend<T> {}
unsafe impl<T> Sync for ForceSend<T> {}

impl<T: Deref> Deref for ForceSend<T> {
    type Target = T::Target;
    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        self.0.deref()
    }
}

impl<T: DerefMut> DerefMut for ForceSend<T> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.deref_mut()
    }
}

/// 被调用时唤醒当前线程的 waker。
struct BlockingWaker;

impl Wake for BlockingWaker {
    fn wake(self: Arc<Self>) {
        log::trace!("block waker wakes");
    }
}

/// 在当前线程上同步地把一个 future 执行到结束。
/// 由于该函数运行在内核态，当内部 future 处于 pending 时
/// 并不会切换到其它线程，而是反复轮询同一个 future 直到它就绪。
#[allow(dead_code)]
pub fn block_on<T>(fut: impl Future<Output = T>) -> T {
    // 先把 future 固定下来，才能对其进行轮询。
    let mut pinned = Box::pin(fut);

    let block_waker = Arc::new(BlockingWaker).into();
    let mut poll_cx = Context::from_waker(&block_waker);

    // 循环轮询直至 future 完成。
    loop {
        match pinned.as_mut().poll(&mut poll_cx) {
            Poll::Ready(value) => return value,
            Poll::Pending => continue,
        }
    }
}

pub enum SelectSide<T1, T2> {
    Output1(T1),
    Output2(T2),
}

/// 同时对两个 future 进行选择（select）。
/// 注意 future1 的优先级高于 future2。
pub struct DualSelect<T1, T2, F1, F2>
where
    F1: Future<Output = T1>,
    F2: Future<Output = T2>,
{
    future1: F1,
    future2: F2,
}

impl<T1, T2, F1, F2> DualSelect<T1, T2, F1, F2>
// ★[借鉴·Chronix] 下 10 行沿用自 Chronix:os/src/utils/async_utils.rs
where
    F1: Future<Output = T1>,
    F2: Future<Output = T2>,
{
    #[allow(dead_code)]
    pub fn new(future1: F1, future2: F2) -> Self {
        Self { future1, future2 }
    }
}

impl<T1, T2, F1, F2> Future for DualSelect<T1, T2, F1, F2>
where
    F1: Future<Output = T1>,
    F2: Future<Output = T2>,
{
    type Output = SelectSide<T1, T2>;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = unsafe { self.get_unchecked_mut() };
        let first_poll = unsafe { Pin::new_unchecked(&mut inner.future1).poll(cx) };
        if first_poll.is_ready() {
            return Poll::Ready(SelectSide::Output1(ready!(first_poll)));
        }
        let second_poll = unsafe { Pin::new_unchecked(&mut inner.future2).poll(cx) };
        if second_poll.is_ready() {
            return Poll::Ready(SelectSide::Output2(ready!(second_poll)));
        }
        Poll::Pending
    }
}

pub struct ErasedFuture<'a, T> {
    futures: Vec<Async<'a, T>>,
    has_returned: bool,
}
#[allow(dead_code)]
impl<'a, T> ErasedFuture<'a, T> {
    // ★[借鉴·Chronix] 下 19 行沿用自 Chronix:os/src/utils/async_utils.rs
    pub fn new() -> Self {
        Self {
            futures: Vec::new(),
            has_returned: false,
        }
    }
    pub fn push(&mut self, future: Async<'a, T>) {
        self.futures.push(future);
    }

    pub fn new_with(futures: Vec<Async<'a, T>>) -> Self {
        debug_assert!(futures.len() > 0);
        Self {
            futures,
            has_returned: false,
        }
    }
}

impl<T> Future for ErasedFuture<'_, T> {
    type Output = (usize, T);

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let state = unsafe { self.get_unchecked_mut() };
        if state.has_returned {
            return Poll::Pending;
        }

        for (idx, fut) in state.futures.iter_mut().enumerate() {
            let poll_res = unsafe { Pin::new_unchecked(fut).poll(cx) };
            if let Poll::Ready(value) = poll_res {
                state.has_returned = true;
                return Poll::Ready((idx, value));
            }
        }

        Poll::Pending
    }
}

struct YieldOnce {
    has_yielded: bool,
}

impl YieldOnce {
    const fn new() -> Self {
        Self { has_yielded: false }
    }
}

impl Future for YieldOnce {
    // ★[借鉴·Chronix] 下 14 行沿用自 Chronix:os/src/utils/async_utils.rs
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        match self.has_yielded {
            true => Poll::Ready(()),
            false => {
                self.has_yielded = true;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }
}

/// 主动让出当前线程（调度器将切换到下一个线程执行）
pub async fn yield_now() {
    YieldOnce::new().await;
}

struct ParkOnce {
    has_suspended: bool,
}
#[allow(dead_code)]
impl ParkOnce {
    const fn new() -> Self {
        Self {
            has_suspended: false,
        }
    }
}

impl Future for ParkOnce {
    // ★[借鉴·Chronix] 下 13 行沿用自 Chronix:os/src/utils/async_utils.rs
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context) -> Poll<Self::Output> {
        match self.has_suspended {
            true => Poll::Ready(()),
            false => {
                self.has_suspended = true;
                Poll::Pending
            }
        }
    }
}

struct ParkForever;

impl Future for ParkForever {
    type Output = ();

    fn poll(self: Pin<&mut Self>, _cx: &mut Context) -> Poll<Self::Output> {
        Poll::Pending
    }
}

pub async fn suspend_now() {
    ParkOnce::new().await
}

pub async fn suspend_forever() {
    ParkForever.await
}

pub type Async<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 把一个 future（通常是 async 块）封装成 `Async<T::Output>`。
/// 典型用法如下：
/// ```
/// fn stat(&self) -> ASysResult<NodeStat> {
///     dyn_future(async {
///         let f = self.lock.lock().await.stat();
///         f.await
///     })
/// }
/// ```
#[allow(dead_code)]
pub fn dyn_future<'a, T: Future + Send + 'a>(async_blk: T) -> Async<'a, T::Output> {
    Box::pin(async_blk)
}
