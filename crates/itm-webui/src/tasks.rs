//! 通用后台任务进度：把会跑几秒以上的操作丢到后台线程，前端按任务号轮询进度。
//!
//! 为什么需要：界面是「请求-响应」模型，导出/备份/恢复/合并这类操作一旦同步执行，
//! 页面就只能干等——用户看不到是在干活还是卡死，容易误判断而强行关掉。
//! 这里统一成：立刻返回任务号 → 后台线程执行 → 前端 200ms 轮询阶段/百分比/明细 →
//! 完成后拿到结果或可读错误。
//!
//! 红线对齐：
//! - 数据不丢：任务失败时保留错误与已完成步骤明细，前端可重试；不静默丢结果。
//! - 空闲为零：没有任务时不跑任何轮询线程，进度由任务线程自己写。

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// 允许同时存在的任务数上限：防前端重复点导致线程堆积（超出的会被拒绝并提示）。
const MAX_ACTIVE_TASKS: usize = 12;
/// 已完成任务保留时长（秒）：够前端轮询拿到结果即可。
const KEEP_FINISHED_SECS: u64 = 600;
/// 明细最多保留条数。
const MAX_DETAILS: usize = 200;

#[derive(Clone, Debug, PartialEq)]
pub enum TaskState {
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug)]
pub struct TaskSnapshot {
    pub id: String,
    pub label: String,
    pub state: TaskState,
    /// 阶段文案，如「正在打包照片（3/120）」。
    pub phase: String,
    /// 0–100；`None` 表示无法估算（前端显示不确定态滚动条）。
    pub percent: Option<u8>,
    pub details: Vec<String>,
    pub error: Option<String>,
    /// 失败/成功后的可重试提示（同一操作可直接再点一次）。
    pub retryable: bool,
    pub cancelled: bool,
    pub elapsed_secs: u64,
    pub result: Option<Value>,
}

impl TaskSnapshot {
    pub fn to_json(&self) -> Value {
        json!({
            "task": self.id,
            "label": self.label,
            "running": self.state == TaskState::Running,
            "state": match self.state {
                TaskState::Running => "running",
                TaskState::Done => "done",
                TaskState::Failed => "failed",
            },
            "phase": self.phase,
            "percent": self.percent,
            "details": self.details,
            "error": self.error,
            "retryable": self.retryable,
            "cancelled": self.cancelled,
            "elapsed_secs": self.elapsed_secs,
            "result": self.result,
        })
    }
}

struct Task {
    id: String,
    /// 实例令牌：同 id 被重新登记时递增，旧 TaskHandle 只允许修改仍持有该令牌的同一届任务。
    token: u64,
    label: String,
    state: TaskState,
    phase: String,
    percent: Option<u8>,
    details: Vec<String>,
    error: Option<String>,
    cancelled: Arc<AtomicBool>,
    started: Instant,
    finished_at: Option<Instant>,
    result: Option<Value>,
    retryable: bool,
}

impl Task {
    fn snapshot(&self) -> TaskSnapshot {
        TaskSnapshot {
            id: self.id.clone(),
            label: self.label.clone(),
            state: self.state.clone(),
            phase: self.phase.clone(),
            percent: self.percent,
            details: self.details.clone(),
            error: self.error.clone(),
            retryable: self.retryable,
            cancelled: self.cancelled.load(Ordering::SeqCst),
            elapsed_secs: self
                .finished_at
                .unwrap_or_else(Instant::now)
                .saturating_duration_since(self.started)
                .as_secs(),
            result: self.result.clone(),
        }
    }
}

/// 后台任务句柄：任务线程用它更新阶段/百分比/明细、检查取消、写入结果。
#[derive(Clone)]
pub struct TaskHandle {
    tasks: Arc<Mutex<BTreeMap<String, Task>>>,
    id: String,
    token: u64,
    cancelled: Arc<AtomicBool>,
}

impl TaskHandle {
    pub fn id(&self) -> &str {
        &self.id
    }

    /// 更新阶段与百分比（percent 传 None 表示不确定态）。
    pub fn stage(&self, phase: impl Into<String>, percent: Option<u8>) {
        self.with_task(|t| {
            t.phase = phase.into();
            t.percent = percent.map(|p| p.min(100));
        });
    }

    /// 只更新百分比（阶段文案不变）。
    pub fn percent(&self, percent: u8) {
        self.with_task(|t| t.percent = Some(percent.min(100)));
    }

    /// 追加一条明细（自动去重相邻重复，最多保留 MAX_DETAILS 条）。
    pub fn detail(&self, text: impl Into<String>) {
        let text = text.into();
        if text.trim().is_empty() {
            return;
        }
        self.with_task(|t| {
            if t.details.last() == Some(&text) {
                return;
            }
            t.details.push(text);
            if t.details.len() > MAX_DETAILS {
                let drop = t.details.len() - MAX_DETAILS;
                t.details.drain(0..drop);
            }
        });
    }

    /// 阶段 + 百分比 + 明细一步到位（常用组合）。
    pub fn step(&self, phase: impl Into<String>, percent: Option<u8>, detail: Option<String>) {
        self.stage(phase, percent);
        if let Some(d) = detail {
            self.detail(d);
        }
    }

    /// 按已处理/总数换算百分比（total 为 0 时返回 None）。
    pub fn progress(&self, done: usize, total: usize, base: u8, span: u8) {
        if total == 0 {
            return;
        }
        let ratio = (done.min(total) as f64) / (total as f64);
        let pct = base as f64 + ratio * span as f64;
        self.percent(pct.round().min(100.0) as u8);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    fn with_task(&self, f: impl FnOnce(&mut Task)) {
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(task) = map.get_mut(&self.id) {
                if task.token != self.token {
                    return;
                }
                f(task);
            }
        }
    }

    fn finish_ok(&self, result: Option<Value>, final_phase: Option<String>) {
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(task) = map.get_mut(&self.id) {
                if task.token != self.token {
                    return;
                }
                task.state = TaskState::Done;
                task.percent = Some(100);
                if let Some(p) = final_phase {
                    task.phase = p;
                }
                task.finished_at = Some(Instant::now());
                task.result = result;
            }
        }
    }

    /// 对外暴露的成功收尾（同步执行的耗时操作在请求线程里跑完后调用）。
    pub fn succeed(&self, result: Option<Value>, final_phase: impl Into<String>) {
        self.finish_ok(result, Some(final_phase.into()));
    }

    /// 对外暴露的失败收尾：保留已完成步骤的明细，并标记可重试。
    pub fn fail(&self, error: impl Into<String>) {
        self.finish_err(error.into(), true);
    }

    fn finish_err(&self, error: String, retryable: bool) {
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(task) = map.get_mut(&self.id) {
                if task.token != self.token {
                    return;
                }
                let was_cancelled = task.cancelled.load(Ordering::SeqCst);
                task.state = TaskState::Failed;
                if was_cancelled {
                    // 用户主动取消不是失败：阶段显示「已停止」、不显示错误红字。
                    task.phase = "已停止".into();
                    task.error = None;
                    task.retryable = false;
                } else {
                    task.error = Some(error.clone());
                    task.retryable = retryable;
                    task.phase = "失败".into();
                }
                task.details.push(if was_cancelled {
                    "✓ 已取消（已停止生成）".to_string()
                } else {
                    format!("✗ {error}")
                });
                if task.details.len() > MAX_DETAILS {
                    let drop = task.details.len() - MAX_DETAILS;
                    task.details.drain(0..drop);
                }
                task.finished_at = Some(Instant::now());
            }
        }
    }
}

/// 任务注册表：一个进程一份，挂在 AppState 上。
#[derive(Default)]
pub struct TaskRegistry {
    tasks: Arc<Mutex<BTreeMap<String, Task>>>,
    seq: AtomicU64,
    /// 正在跑的任务数（用于并发上限判断）；用 Arc 以便任务线程递减。
    active: Arc<AtomicU64>,
}

impl TaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn next_id(&self) -> String {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let n = self.seq.fetch_add(1, Ordering::SeqCst);
        format!("t{ms}-{n}")
    }

    pub fn active_count(&self) -> u64 {
        self.active.load(Ordering::SeqCst)
    }

    /// 前端自己带任务号登记（耗时操作在请求线程里同步执行，但进度实时可读）。
    ///
    /// 为什么不让后端生成任务号：响应要等操作跑完才返回，任务号必须在那之前就交给前端。
    /// 前端先 showProgress(taskId) 再发 POST，POST 里带上同一个 id，进度就不会断。
    pub fn begin(&self, id: &str, label: &str) -> TaskHandle {
        self.purge_finished();
        // 空任务号不能共用 "" 键反复覆盖（否则进度互相串写且永远无法按 id 查到），自动生成唯一内部任务号。
        let owned_id;
        let id: &str = if id.trim().is_empty() {
            owned_id = self.next_id();
            &owned_id
        } else {
            id
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let token = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let task = Task {
            id: id.to_string(),
            token,
            label: label.to_string(),
            state: TaskState::Running,
            phase: "准备中".into(),
            percent: None,
            details: Vec::new(),
            error: None,
            cancelled: cancelled.clone(),
            started: Instant::now(),
            finished_at: None,
            result: None,
            retryable: false,
        };
        if let Ok(mut map) = self.tasks.lock() {
            map.insert(id.to_string(), task);
        }
        TaskHandle {
            tasks: self.tasks.clone(),
            id: id.to_string(),
            token,
            cancelled,
        }
    }

    /// 启动一个后台任务并立刻返回任务号；`work` 在独立线程执行。
    ///
    /// `work` 返回 `Ok(result)` 视为成功（result 会存下来供前端取用），
    /// `Err(msg)` 视为失败并原样展示给用户。
    pub fn spawn<F>(&self, label: &str, work: F) -> Result<TaskHandle, String>
    where
        F: FnOnce(&TaskHandle) -> Result<Value, String> + Send + 'static,
    {
        self.purge_finished();
        if self.active_count() >= MAX_ACTIVE_TASKS as u64 {
            return Err("同时进行的操作太多，请等当前操作完成后再试".into());
        }
        let id = self.next_id();
        let cancelled = Arc::new(AtomicBool::new(false));
        let token = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let task = Task {
            id: id.clone(),
            token,
            label: label.to_string(),
            state: TaskState::Running,
            phase: "准备中".into(),
            percent: None,
            details: Vec::new(),
            error: None,
            cancelled: cancelled.clone(),
            started: Instant::now(),
            finished_at: None,
            result: None,
            retryable: false,
        };
        if let Ok(mut map) = self.tasks.lock() {
            map.insert(id.clone(), task);
        } else {
            return Err("任务注册失败".into());
        }
        self.active.fetch_add(1, Ordering::SeqCst);
        let handle = TaskHandle {
            tasks: self.tasks.clone(),
            id: id.clone(),
            token,
            cancelled,
        };
        let worker = handle.clone();
        let active = self.active.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("itm-task-{id}"))
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&worker)));
                match result {
                    Ok(Ok(value)) => worker.finish_ok(Some(value), Some("已完成".into())),
                    Ok(Err(e)) => worker.finish_err(e, true),
                    Err(_) => worker.finish_err("操作异常中断（内部错误），可重试".into(), true),
                }
                active.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.active.fetch_sub(1, Ordering::SeqCst);
            if let Ok(mut map) = self.tasks.lock() {
                map.remove(&id);
            }
            return Err("无法启动后台任务（线程创建失败）".into());
        }
        Ok(handle)
    }

    pub fn snapshot(&self, id: &str) -> Option<TaskSnapshot> {
        self.purge_finished();
        self.tasks
            .lock()
            .ok()
            .and_then(|map| map.get(id).map(|t| t.snapshot()))
    }

    /// 任务是否已收到取消请求，供长任务在循环检查点主动停下。
    pub fn is_cancelled(&self, id: &str) -> bool {
        self.tasks.lock().ok()
            .and_then(|map| map.get(id).map(|t| t.cancelled.load(Ordering::SeqCst)))
            .unwrap_or(false)
    }

    /// 前端取消：置位取消标记，由任务自己在下一个检查点停下。
    pub fn cancel(&self, id: &str) -> bool {
        if let Ok(map) = self.tasks.lock() {
            if let Some(t) = map.get(id) {
                if t.state == TaskState::Running {
                    t.cancelled.store(true, Ordering::SeqCst);
                    return true;
                }
            }
        }
        false
    }

    /// 已完成任务列表（供界面显示最近操作，最多 20 条）。
    pub fn recent(&self, limit: usize) -> Vec<TaskSnapshot> {
        self.purge_finished();
        let mut out: Vec<TaskSnapshot> = self
            .tasks
            .lock()
            .map(|map| {
                map.values()
                    .filter(|t| t.state != TaskState::Running)
                    .map(|t| t.snapshot())
                    .collect()
            })
            .unwrap_or_default();
        out.reverse();
        out.truncate(limit);
        out
    }

    /// 清掉过期的已完成任务记录。
    fn purge_finished(&self) {
        let now = Instant::now();
        if let Ok(mut map) = self.tasks.lock() {
            map.retain(|_, t| match t.finished_at {
                Some(at) => now.saturating_duration_since(at).as_secs() < KEEP_FINISHED_SECS,
                None => true,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn wait_done(reg: &TaskRegistry, id: &str) -> TaskSnapshot {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let snap = reg.snapshot(id).expect("任务应存在");
            if snap.state != TaskState::Running {
                return snap;
            }
            assert!(Instant::now() < deadline, "任务未在期限内结束");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn task_reports_progress_and_result() {
        let reg = TaskRegistry::new();
        let handle = reg
            .spawn("测试任务", |h| {
                for i in 1..=5 {
                    h.step(
                        format!("处理第 {i} / 5 项"),
                        Some((i as u8) * 20),
                        Some(format!("✓ 第 {i} 项")),
                    );
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(json!({ "count": 5 }))
            })
            .unwrap();
        let snap = wait_done(&reg, handle.id());
        assert_eq!(snap.state, TaskState::Done);
        assert_eq!(snap.percent, Some(100));
        assert_eq!(snap.details.len(), 5);
        assert!(snap.details[0].starts_with('✓'));
        assert_eq!(snap.result.unwrap()["count"], 5);
        assert_eq!(reg.active_count(), 0);
    }

    #[test]
    fn task_failure_is_readable_and_retryable() {
        let reg = TaskRegistry::new();
        let handle = reg
            .spawn("会失败的任务", |h| {
                h.detail("✓ 第一步完成");
                Err("磁盘空间不足".to_string())
            })
            .unwrap();
        let snap = wait_done(&reg, handle.id());
        assert_eq!(snap.state, TaskState::Failed);
        assert_eq!(snap.error.as_deref(), Some("磁盘空间不足"));
        assert!(snap.retryable);
        assert!(snap.details.iter().any(|d| d.contains("磁盘空间不足")));
    }

    #[test]
    fn cancel_flag_is_visible_to_worker() {
        let reg = TaskRegistry::new();
        let handle = reg
            .spawn("可取消任务", |h| {
                for i in 0..200 {
                    if h.is_cancelled() {
                        return Err("用户取消".to_string());
                    }
                    h.percent((i % 100) as u8);
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(Value::Null)
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(reg.cancel(handle.id()));
        let snap = wait_done(&reg, handle.id());
        assert_eq!(snap.state, TaskState::Failed);
        assert!(snap.cancelled);
        assert!(snap.details.iter().any(|d| d.contains("已取消")));
    }

    #[test]
    fn percentage_never_exceeds_bounds() {
        let reg = TaskRegistry::new();
        let handle = reg
            .spawn("越界检查", |h| {
                h.percent(255);
                h.progress(999, 10, 90, 50);
                Ok(Value::Null)
            })
            .unwrap();
        let snap = wait_done(&reg, handle.id());
        assert_eq!(snap.percent, Some(100));
    }

    #[test]
    fn empty_details_are_skipped_but_stages_still_update() {
        let reg = TaskRegistry::new();
        let handle = reg
            .spawn("空明细", |h| {
                h.detail("");
                h.detail("   ");
                h.stage("第二阶段", Some(40));
                Ok(Value::Null)
            })
            .unwrap();
        let snap = wait_done(&reg, handle.id());
        assert!(snap.details.is_empty());
        assert_eq!(snap.phase, "已完成");
    }

    #[test]
    fn same_id_rebegin_old_handle_cannot_overwrite_new_task() {
        let reg = TaskRegistry::new();
        let h1 = reg.begin("dup-task", "第一批");
        h1.stage("旧阶段", Some(30));
        let h2 = reg.begin("dup-task", "第二批");
        h1.stage("旧任务晚到阶段", Some(99));
        h1.succeed(Some(json!("old")), "旧完成");
        h1.fail("旧失败");

        let snap = reg.snapshot("dup-task").expect("新任务应在 map 中");
        assert_eq!(snap.label, "第二批");
        assert_eq!(snap.state, TaskState::Running, "旧 handle 不得把新任务标完成");
        assert_eq!(snap.error, None);
        assert_ne!(snap.result, Some(json!("old")));

        h2.succeed(Some(json!("new")), "已完成");
        let snap2 = reg.snapshot("dup-task").unwrap();
        assert_eq!(snap2.state, TaskState::Done);
        assert_eq!(snap2.result, Some(json!("new")));
    }
}