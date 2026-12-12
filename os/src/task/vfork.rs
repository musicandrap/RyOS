//! 真 vfork(CLONE_VFORK)的父挂起完成量。
//!
//! posix_spawn / vfork 语义:子进程【共享】父的地址空间(零拷贝),父进程【挂起】,
//! 直到子调用 execve(换到全新地址空间)或 exit。挂起期间只有子在共享地址空间/栈上
//! 运行,父不动 → 无并发写栈、无 200MB CoW 拷贝。原实现为回避"共享却不挂父"的段错
//! 而改成 CoW 拷贝整个地址空间,巨型进程(rustc/cargo)派生链接器时每次拷 ~5 万页 →
//! 链接慢 ~500×。本原语补上"父挂起",从而可安全回到零拷贝共享路径。
use crate::sync::mutex::SpinNoIrqLock;
use alloc::sync::Arc;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll, Waker};

/// vfork 完成量:仅 vfork 子任务持有;子 execve/exit 时 `complete()` 唤醒挂起的父。
pub struct VforkDone {
    done: AtomicBool,
    waker: SpinNoIrqLock<Option<Waker>>,
}

impl VforkDone {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            waker: SpinNoIrqLock::new(None),
        })
    }

    /// 子 execve(换新空间后)或 exit 时调用：标记完成并唤醒父；可安全重复调用。
    pub fn complete(&self) {
        // done 发布与 waker 槽操作由同一把锁串行；实际 wake 在锁外，避免调度回调重入此锁。
        let waker = {
            let mut slot = self.waker.lock();
            self.done.store(true, Ordering::Release);
            slot.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// Whether this completion has already released the vfork parent.
    ///
    /// The child keeps the immutable `Arc<VforkDone>` after a successful exec,
    /// so presence of the field alone does not mean it is still in the vfork
    /// critical phase.  The bit is monotonic for the object's lifetime.
    #[inline]
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// 父在 clone(VFORK) 后 await 此 future,挂起直到子 complete。
    pub fn wait(self: Arc<Self>) -> VforkWait {
        VforkWait(self)
    }
}

pub struct VforkWait(Arc<VforkDone>);

impl Future for VforkWait {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        // 调用 vfork 的线程也可能被同组另一线程 exec 终止；让它先返回 syscall
        // 边界完成本地 do_exit，不能继续无限等待子任务。
        if crate::task::current_task().map_or(false, |task| task.exit_requested()) {
            self.0.waker.lock().take();
            return Poll::Ready(());
        }
        if self.0.done.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        let mut slot = self.0.waker.lock();
        // 与 complete 在同一锁内复检，闭合“complete 取空后才登记 stale waker”的竞窗。
        if self.0.done.load(Ordering::Acquire) {
            return Poll::Ready(());
        }
        if slot.as_ref().map_or(true, |old| !old.will_wake(cx.waker())) {
            *slot = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}
