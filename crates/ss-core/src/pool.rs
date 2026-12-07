//! 轻量级常驻搜索线程池（零外部依赖）。
//!
//! 避免每次击键搜索都通过 `std::thread::scope` 反复创建并销毁操作系统线程。
//! 后台工作线程常驻休眠，收到批次后按原子下标动态领取任务；调用线程自身也参与执行，
//! 并在确认「所有任务均已执行完成且没有任何工作线程仍持有批次引用」后才返回。

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

/// 搜索线程池最大并发度（扫描受内存带宽限制，过高无益）。
pub(crate) const MAX_WORKERS: usize = 8;

/// 当前批次的共享执行上下文（位于调用方栈上，由 `PoolState::active_workers` 严格守护生命周期）。
struct ActiveBatch {
    env: *const (),
    call: unsafe fn(*const (), usize),
    total: usize,
    next: AtomicUsize,
}

unsafe impl Send for ActiveBatch {}
unsafe impl Sync for ActiveBatch {}

struct PoolState {
    generation: u64,
    batch: Option<*const ActiveBatch>,
    /// 当前正在读取/执行本批次的后台工作线程数量。
    active_workers: usize,
}

// 裸指针只在 `batch.is_some()` 或 `active_workers > 0` 期间有效；
// 调用线程阻塞等待 `active_workers == 0` 后才会离开栈帧。
unsafe impl Send for PoolState {}

struct Shared {
    /// 串行化批次提交，避免并发测试或多线程同时提交时互相覆盖。
    submit_lock: Mutex<()>,
    state: Mutex<PoolState>,
    wake_workers: Condvar,
    wake_caller: Condvar,
    worker_count: usize,
}

static POOL: OnceLock<Shared> = OnceLock::new();

fn pool() -> &'static Shared {
    POOL.get_or_init(|| {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, MAX_WORKERS);
        Shared {
            submit_lock: Mutex::new(()),
            state: Mutex::new(PoolState {
                generation: 0,
                batch: None,
                active_workers: 0,
            }),
            wake_workers: Condvar::new(),
            wake_caller: Condvar::new(),
            worker_count: workers,
        }
    })
}

/// 惰性启动后台工作线程（调用线程本身占 1 个并发槽，后台启动 `worker_count - 1` 个线程）。
fn ensure_started() -> &'static Shared {
    static STARTED: OnceLock<()> = OnceLock::new();
    let shared = pool();
    STARTED.get_or_init(|| {
        let bg = shared.worker_count.saturating_sub(1);
        for _ in 0..bg {
            std::thread::spawn(move || worker_loop(shared));
        }
    });
    shared
}

fn worker_loop(shared: &'static Shared) {
    let mut seen_gen = 0u64;
    loop {
        let batch_ptr = {
            let mut st = shared.state.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if st.generation != seen_gen {
                    if let Some(ptr) = st.batch {
                        seen_gen = st.generation;
                        // 在释放锁之前登记活跃引用，保证调用方在计数归零前绝不返回。
                        st.active_workers += 1;
                        break ptr;
                    }
                    // 批次已经提前结束并清空，同步代数继续等待下一轮。
                    seen_gen = st.generation;
                }
                st = shared.wake_workers.wait(st).unwrap_or_else(|p| p.into_inner());
            }
        };

        // SAFETY: `active_workers >= 1` 期间调用线程会阻塞等待，栈上的 `ActiveBatch` 必然存活。
        let batch = unsafe { &*batch_ptr };
        drain_tasks(batch);

        let mut st = shared.state.lock().unwrap_or_else(|p| p.into_inner());
        st.active_workers -= 1;
        if st.active_workers == 0 && st.batch.is_none() {
            shared.wake_caller.notify_one();
        }
    }
}

/// 动态领取并执行 `batch` 中的任务，直到 `next >= total`。
fn drain_tasks(batch: &ActiveBatch) {
    loop {
        let idx = batch.next.fetch_add(1, Ordering::Relaxed);
        if idx >= batch.total {
            break;
        }
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
            (batch.call)(batch.env, idx);
        }));
    }
}

/// 返回线程池并发度。
pub(crate) fn parallelism() -> usize {
    pool().worker_count
}

/// 在常驻线程池上并行执行 `0..count` 共 `count` 个任务，全部完成后返回。
pub(crate) fn parallel_for<F>(count: usize, f: F)
where
    F: Fn(usize) + Sync,
{
    if count == 0 {
        return;
    }
    if count == 1 || parallelism() <= 1 {
        for i in 0..count {
            f(i);
        }
        return;
    }

    let shared = ensure_started();
    let _submit = shared.submit_lock.lock().unwrap_or_else(|p| p.into_inner());

    unsafe fn trampoline<F: Fn(usize) + Sync>(env: *const (), idx: usize) {
        let func = &*(env as *const F);
        func(idx);
    }

    let batch = ActiveBatch {
        env: (&f as *const F).cast::<()>(),
        call: trampoline::<F>,
        total: count,
        next: AtomicUsize::new(0),
    };

    // 发布批次并唤醒后台工作线程。
    {
        let mut st = shared.state.lock().unwrap_or_else(|p| p.into_inner());
        st.generation = st.generation.wrapping_add(1);
        st.batch = Some(&batch as *const ActiveBatch);
        shared.wake_workers.notify_all();
    }

    // 调用线程自身也参与领取任务；返回时 `0..count` 所有下标均已被领取。
    drain_tasks(&batch);

    // 关闭新进入通道，并阻塞至所有已进入本批次的后台工作线程全部退出。
    let mut st = shared.state.lock().unwrap_or_else(|p| p.into_inner());
    st.batch = None;
    while st.active_workers > 0 {
        st = shared.wake_caller.wait(st).unwrap_or_else(|p| p.into_inner());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_for_executes_every_task_exactly_once() {
        for round in 0..20 {
            let n = 64 + round;
            let hits: Vec<AtomicUsize> = (0..n).map(|_| AtomicUsize::new(0)).collect();
            parallel_for(n, |i| {
                hits[i].fetch_add(1, Ordering::Relaxed);
            });
            for (i, h) in hits.iter().enumerate() {
                assert_eq!(h.load(Ordering::Relaxed), 1, "round={round} idx={i}");
            }
        }
    }

    #[test]
    fn parallel_for_handles_zero_and_one() {
        let count = AtomicUsize::new(0);
        parallel_for(0, |_| {
            count.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(count.load(Ordering::Relaxed), 0);
        parallel_for(1, |i| {
            assert_eq!(i, 0);
            count.fetch_add(1, Ordering::Relaxed);
        });
        assert_eq!(count.load(Ordering::Relaxed), 1);
    }
}
