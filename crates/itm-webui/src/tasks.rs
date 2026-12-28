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
/// 已确认已完成任务保留时长（秒）：够前端查看结果即可。
const KEEP_FINISHED_SECS: u64 = 600;
/// 未确认（用户尚未看过/处理）的完成/失败任务最多保留条数：失败绝不按时间悄悄消失，只按数量兜底防膨胀。
const MAX_UNACKED_FINISHED: usize = 30;
/// 任务表总条数上限：超出时优先淘汰最老的已确认完成任务。
const MAX_TOTAL_TASKS: usize = 80;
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
    /// 任务类型：export / backup / upload / update / gc / general 等，供前端分发「重试/去处理/打开文件」。
    pub kind: String,
    /// 上下文参数（只放小体积描述与路径，绝不放文件字节/base64），供刷新页面后恢复重试或定位。
    pub context: Value,
    /// 结束后是否已被用户确认知晓（未确认的完成/失败显示在任务栏未读区且不被定时清理）。
    pub acknowledged: bool,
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
            "kind": self.kind,
            "context": self.context,
            "acknowledged": self.acknowledged,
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
    kind: String,
    context: Value,
    acknowledged: bool,
    /// 服务端重放用的原始参数（不进 to_json，避免轮询大 payload；任务被淘汰时随结构体释放）。
    retry_payload: Option<Value>,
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
            kind: self.kind.clone(),
            context: self.context.clone(),
            acknowledged: self.acknowledged,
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

    /// 记录服务端一键重试所需的原始参数（只存内存，不随进度轮询下发）。
    pub fn set_retry_payload(&self, payload: Value) {
        self.with_task(|t| t.retry_payload = Some(payload));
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
                // 幂等：已被 work 内部手动 settle 过或旧令牌句柄一律不再覆盖。
                if task.token != self.token || task.state != TaskState::Running {
                    return;
                }
                task.state = TaskState::Done;
                task.percent = Some(100);
                task.acknowledged = false;
                if let Some(p) = final_phase {
                    task.phase = p;
                }
                task.finished_at = Some(Instant::now());
                if result.is_some() {
                    task.result = result;
                }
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

    /// 部分完成（如批量上传有新增也有失败）：状态记为完成，result 带 failed 列表，
    /// 由前端据 failed 非空给出琥珀色「部分失败」提示与「仅重试失败项」入口。
    pub fn partial(&self, result: Value, phase: impl Into<String>) {
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(task) = map.get_mut(&self.id) {
                if task.token != self.token || task.state != TaskState::Running {
                    return;
                }
                task.state = TaskState::Done;
                task.percent = Some(100);
                task.acknowledged = false;
                task.phase = phase.into();
                task.finished_at = Some(Instant::now());
                task.result = Some(result);
            }
        }
    }

    /// 失败但同时保留结构化结果（如批量上传失败时仍需把每张失败原因交给前端重试）。
    pub fn fail_with_result(&self, error: impl Into<String>, result: Value) {
        self.finish_err(error.into(), true);
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(task) = map.get_mut(&self.id) {
                if task.token == self.token {
                    task.result = Some(result);
                }
            }
        }
    }

    fn finish_err(&self, error: String, retryable: bool) {
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(task) = map.get_mut(&self.id) {
                if task.token != self.token || task.state != TaskState::Running {
                    return;
                }
                let was_cancelled = task.cancelled.load(Ordering::SeqCst);
                task.state = TaskState::Failed;
                task.acknowledged = false;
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
#[derive(Clone, Default)]
pub struct TaskRegistry {
    tasks: Arc<Mutex<BTreeMap<String, Task>>>,
    seq: Arc<AtomicU64>,
    /// 正在跑的任务数（用于并发上限判断）；用 Arc 以便任务线程递减。
    active: Arc<AtomicU64>,
    /// 恢复备份等独占维护期间禁止登记新的后台任务（与 tasks map 锁内原子检查配套，杜绝「先检查后登记」TOCTOU）。
    background_paused: Arc<AtomicBool>,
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

    /// 独占维护（如恢复备份）开始前置位：此后任何后台 spawn 在 map 锁内直接拒绝，不再登记 Running 任务。
    pub fn set_background_paused(&self, paused: bool) {
        self.background_paused.store(paused, Ordering::SeqCst);
    }

    pub fn is_background_paused(&self) -> bool {
        self.background_paused.load(Ordering::SeqCst)
    }

    /// 前端自己带任务号登记（耗时操作在请求线程里同步执行，但进度实时可读）。
    ///
    /// 为什么不让后端生成任务号：响应要等操作跑完才返回，任务号必须在那之前就交给前端。
    /// 前端先 showProgress(taskId) 再发 POST，POST 里带上同一个 id，进度就不会断。
    pub fn begin(&self, id: &str, label: &str) -> TaskHandle {
        self.begin_typed(id, label, "general", Value::Null)
    }

    /// 带类型与上下文登记任务（耗时操作在请求线程同步执行时使用）。
    pub fn begin_typed(&self, id: &str, label: &str, kind: &str, context: Value) -> TaskHandle {
        self.purge_finished();
        let mut map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        // 空任务号自动生成唯一内部任务号；同号已有 Running 任务时绝不顶掉运行中任务，自动换发不冲突的新号。
        // 已结束（非 Running）的同号允许复用原 id（前端带同一任务号轮询同步耗时操作），旧令牌 handle 不能改新任务。
        let final_id = if id.trim().is_empty() {
            self.next_id()
        } else if map.get(id).map(|t| t.state == TaskState::Running).unwrap_or(false) {
            loop {
                let cand = self.next_id();
                if !map.get(&cand).map(|t| t.state == TaskState::Running).unwrap_or(false) {
                    break cand;
                }
            }
        } else {
            id.to_string()
        };
        let (task, handle) = self.make_task(&final_id, label, kind, context);
        map.insert(final_id, task);
        handle
    }

    fn make_task(&self, id: &str, label: &str, kind: &str, context: Value) -> (Task, TaskHandle) {
        let cancelled = Arc::new(AtomicBool::new(false));
        let token = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let task = Task {
            id: id.to_string(),
            token,
            label: label.to_string(),
            state: TaskState::Running,
            kind: if kind.trim().is_empty() { "general".into() } else { kind.to_string() },
            context: if context.is_null() { json!({}) } else { context },
            acknowledged: true, // 运行中无需确认；结束落结果时自动置为未确认。
            retry_payload: None,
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
        let handle = TaskHandle {
            tasks: self.tasks.clone(),
            id: id.to_string(),
            token,
            cancelled,
        };
        (task, handle)
    }

    /// 启动一个后台任务并立刻返回任务号；`work` 在独立线程执行。
    ///
    /// `work` 返回 `Ok(value)` 视为成功（value 非 null 时存入 result），`Err(msg)` 视为失败；
    /// 若 `work` 内部已手动调用 `succeed/partial/fail` 收尾，外层不重复覆盖其结果与阶段文案。
    pub fn spawn<F>(&self, label: &str, work: F) -> Result<TaskHandle, String>
    where
        F: FnOnce(&TaskHandle) -> Result<Value, String> + Send + 'static,
    {
        self.spawn_as(None, label, "general", Value::Null, work)
    }

    /// 指定任务号（None 自动生成）与业务类型/上下文启动后台任务。
    /// 同一任务号已在运行时拒绝重复启动；计入 active 并发额度，任务结束时自动释放。
    pub fn spawn_as<F>(&self, id: Option<&str>, label: &str, kind: &str, context: Value, work: F) -> Result<TaskHandle, String>
    where
        F: FnOnce(&TaskHandle) -> Result<Value, String> + Send + 'static,
    {
        self.spawn_internal(id, label, kind, context, &[], "", work)
    }

    /// 带单例互斥的后台启动：容量、同 id Running、`singleton_kinds` 运行中互斥与插入计数在同一次 map 锁内完成。
    pub fn spawn_singleton_as<F>(
        &self,
        id: Option<&str>,
        label: &str,
        kind: &str,
        context: Value,
        singleton_kinds: &[&str],
        singleton_err: &str,
        work: F,
    ) -> Result<TaskHandle, String>
    where
        F: FnOnce(&TaskHandle) -> Result<Value, String> + Send + 'static,
    {
        self.spawn_internal(id, label, kind, context, singleton_kinds, singleton_err, work)
    }

    fn spawn_internal<F>(
        &self,
        id: Option<&str>,
        label: &str,
        kind: &str,
        context: Value,
        singleton_kinds: &[&str],
        singleton_err: &str,
        work: F,
    ) -> Result<TaskHandle, String>
    where
        F: FnOnce(&TaskHandle) -> Result<Value, String> + Send + 'static,
    {
        self.purge_finished();
        let requested_id = id.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let task_id = match &requested_id {
            Some(s) => s.clone(),
            None => self.next_id(),
        };
        let (task, handle) = self.make_task(&task_id, label, kind, context);
        {
            let mut map = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if self.background_paused.load(Ordering::SeqCst) {
                return Err("正在恢复备份，请稍后再试".into());
            }
            let running_now = map.values().filter(|t| t.state == TaskState::Running).count();
            if running_now >= MAX_ACTIVE_TASKS {
                return Err("同时进行的操作太多，请等当前操作完成后再试".into());
            }
            if requested_id.is_some()
                && map.get(&task_id).map(|t| t.state == TaskState::Running).unwrap_or(false)
            {
                return Err("该任务已在运行中，请勿重复启动".into());
            }
            if !singleton_kinds.is_empty()
                && map.values().any(|t| {
                    t.state == TaskState::Running && singleton_kinds.iter().any(|k| t.kind == *k)
                })
            {
                let msg = if singleton_err.is_empty() {
                    "已有同类任务正在进行，请等它完成后再试".to_string()
                } else {
                    singleton_err.to_string()
                };
                return Err(msg);
            }
            map.insert(task_id.clone(), task);
            self.active.fetch_add(1, Ordering::SeqCst);
        }
        let worker = handle.clone();
        let active = self.active.clone();
        let handle_token = handle.token;
        let spawned = std::thread::Builder::new()
            .name(format!("itm-task-{task_id}"))
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&worker)));
                match result {
                    Ok(Ok(value)) => {
                        let final_value = if value.is_null() { None } else { Some(value) };
                        worker.finish_ok(final_value, Some("已完成".into()));
                    }
                    Ok(Err(e)) => worker.finish_err(e, true),
                    Err(_) => worker.finish_err("操作异常中断（内部错误），可重试".into(), true),
                }
                active.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            self.active.fetch_sub(1, Ordering::SeqCst);
            if let Ok(mut map) = self.tasks.lock() {
                if map.get(&task_id).map(|t| t.token) == Some(handle_token) {
                    map.remove(&task_id);
                }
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

    /// 正在运行的任务快照（按任务号排序保证顺序稳定），供前端一次请求接管全部进度。
    pub fn active_snapshots(&self) -> Vec<TaskSnapshot> {
        self.purge_finished();
        let mut out: Vec<TaskSnapshot> = self
            .tasks
            .lock()
            .map(|map| {
                map.values()
                    .filter(|t| t.state == TaskState::Running)
                    .map(|t| t.snapshot())
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// 已结束但用户尚未确认知晓的任务（失败、部分失败或后台完成的结果），新的在前。
    pub fn unacked_snapshots(&self) -> Vec<TaskSnapshot> {
        self.purge_finished();
        let mut out: Vec<TaskSnapshot> = self
            .tasks
            .lock()
            .map(|map| {
                map.values()
                    .filter(|t| t.state != TaskState::Running && !t.acknowledged)
                    .map(|t| t.snapshot())
                    .collect()
            })
            .unwrap_or_default();
        out.reverse();
        out
    }

    /// 确认已知悉某条任务结果（清除未读/红点标记；记录仍保留在 recent 供追溯）。
    pub fn ack(&self, id: &str) -> bool {
        if let Ok(mut map) = self.tasks.lock() {
            if let Some(t) = map.get_mut(id) {
                if t.state != TaskState::Running {
                    t.acknowledged = true;
                    return true;
                }
            }
        }
        false
    }

    /// 全部标记为已知悉。
    pub fn ack_all(&self) {
        if let Ok(mut map) = self.tasks.lock() {
            for t in map.values_mut() {
                if t.state != TaskState::Running {
                    t.acknowledged = true;
                }
            }
        }
    }

    /// 指定类型的运行中任务数（用于导出/备份并发上限、同批次防重入等判断）。
    pub fn running_count_by_kinds(&self, kinds: &[&str]) -> usize {
        self.tasks
            .lock()
            .map(|map| {
                map.values()
                    .filter(|t| t.state == TaskState::Running && kinds.iter().any(|k| t.kind == *k))
                    .count()
            })
            .unwrap_or(0)
    }

    /// 查询某 id 的任务当前是否在运行。
    pub fn is_running(&self, id: &str) -> bool {
        self.snapshot(id).map(|s| s.state == TaskState::Running).unwrap_or(false)
    }

    /// 读取任务保存的服务端重试参数（供一键重试重放）。
    pub fn retry_payload(&self, id: &str) -> Option<Value> {
        self.tasks.lock().ok().and_then(|map| map.get(id).and_then(|t| t.retry_payload.clone()))
    }

    /// 清掉过期任务：正在跑与「未确认结果」的绝不按时间清理（失败不静默消失）；
    /// 只对已确认且超过保留期的记录按时间清理，再按数量上限淘汰最老项防无界增长。
    fn purge_finished(&self) {
        let now = Instant::now();
        if let Ok(mut map) = self.tasks.lock() {
            map.retain(|_, t| {
                if t.state == TaskState::Running || !t.acknowledged {
                    return true;
                }
                match t.finished_at {
                    Some(at) => now.saturating_duration_since(at).as_secs() < KEEP_FINISHED_SECS,
                    None => true,
                }
            });
            // 未确认完成的任务数量硬上限：超出时把最老的未确认项视为已确认，交给保留期/总上限回收。
            let mut unacked_ids: Vec<String> = map
                .iter()
                .filter(|(_, t)| t.state != TaskState::Running && !t.acknowledged)
                .map(|(k, _)| k.clone())
                .collect();
            if unacked_ids.len() > MAX_UNACKED_FINISHED {
                unacked_ids.sort();
                let drop_n = unacked_ids.len() - MAX_UNACKED_FINISHED;
                for k in unacked_ids.into_iter().take(drop_n) {
                    if let Some(t) = map.get_mut(&k) {
                        t.acknowledged = true;
                    }
                }
            }
            if map.len() > MAX_TOTAL_TASKS {
                let mut acked_keys: Vec<String> = map
                    .iter()
                    .filter(|(_, t)| t.state != TaskState::Running && t.acknowledged)
                    .map(|(k, _)| k.clone())
                    .collect();
                acked_keys.sort();
                let need = map.len() - MAX_TOTAL_TASKS;
                for k in acked_keys.into_iter().take(need) {
                    map.remove(&k);
                }
            }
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
        // P1-7：同 id 仍在 Running 时 begin_typed 不顶掉运行中任务，自动换发新任务号。
        let h2 = reg.begin("dup-task", "第二批");
        assert_ne!(h1.id(), h2.id(), "运行中同号 begin 必须换发新任务号");
        h1.stage("旧任务阶段更新", Some(40));
        let snap_old = reg.snapshot(h1.id()).expect("旧任务仍应在 map 中且独立存活");
        assert_eq!(snap_old.label, "第一批");
        assert_eq!(snap_old.state, TaskState::Running, "新 begin 不得顶掉仍在运行的旧任务");
        assert_eq!(reg.snapshot(h2.id()).unwrap().label, "第二批");

        h1.succeed(Some(json!("first")), "第一批完成");
        assert_eq!(reg.snapshot(h1.id()).unwrap().state, TaskState::Done);
        assert_eq!(reg.snapshot(h2.id()).unwrap().state, TaskState::Running, "旧任务收尾不影响新任务");

        // 已结束（非 Running）的同 id 允许复用原 id（前端带同一任务号轮询同步耗时操作）；旧令牌句柄不能覆盖新任务。
        let h3 = reg.begin("dup-task", "复用已完成号");
        assert_eq!(h3.id(), "dup-task");
        h1.fail("旧失败");
        let snap = reg.snapshot("dup-task").expect("新任务应在 map 中");
        assert_eq!(snap.label, "复用已完成号");
        assert_eq!(snap.state, TaskState::Running, "旧 handle 不得把新任务标失败");
        assert_eq!(snap.error, None);

        h3.succeed(Some(json!("new")), "已完成");
        h2.succeed(Some(json!("second")), "第二批完成");
        let snap2 = reg.snapshot("dup-task").unwrap();
        assert_eq!(snap2.state, TaskState::Done);
        assert_eq!(snap2.result, Some(json!("new")));
    }

    #[test]
    fn unacked_results_stay_until_ack_and_are_bounded_by_count() {
        let reg = TaskRegistry::new();
        let h = reg.spawn("失败任务", |_h| Err("磁盘满".to_string())).unwrap();
        let snap = wait_done(&reg, h.id());
        assert_eq!(snap.state, TaskState::Failed);
        assert!(!snap.acknowledged, "结束的任务默认未确认");
        let unacked = reg.unacked_snapshots();
        assert!(unacked.iter().any(|t| t.id == h.id()), "失败任务应出现在未确认列表");
        assert!(reg.ack(h.id()), "已结束任务可确认");
        assert!(reg.unacked_snapshots().iter().all(|t| t.id != h.id()), "ack 后应从未确认列表消失");

        // 运行中的任务不能被 ack，且同 id 重复 spawn_as 被拒绝。
        let long = reg.spawn_as(Some("busy-id"), "长任务", "export", json!({}), |h| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !h.is_cancelled() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(Value::Null)
        }).unwrap();
        assert!(!reg.ack("busy-id"), "运行中任务不能确认");
        let dup = reg.spawn_as(Some("busy-id"), "重复启动", "export", json!({}), |_h| Ok(Value::Null));
        assert!(dup.is_err(), "同 id 运行中不得重复启动");
        reg.cancel("busy-id");
        wait_done(&reg, long.id());

        // 未确认任务数量上限：连续完成 40 个未 ack 任务后未确认条数不超过 MAX_UNACKED_FINISHED。
        for i in 0..40 {
            let id = format!("bulk-{i:03}");
            reg.spawn_as(Some(&id), "批量", "upload", json!({}), move |_h| Ok(json!({ "i": i }))).unwrap();
            wait_done(&reg, &id);
        }
        assert!(
            reg.unacked_snapshots().len() <= MAX_UNACKED_FINISHED,
            "未确认结果数量必须有上限，实际 {}",
            reg.unacked_snapshots().len()
        );
    }

    #[test]
    fn manual_settle_not_overwritten_and_retry_payload_hidden_from_json() {
        let reg = TaskRegistry::new();
        let h = reg.spawn_as(Some("manual-1"), "手动收尾", "upload", json!({"batch_id":"b1"}), |h| {
            h.partial(json!({"saved": 2, "failed": ["bad.jpg：损坏"]}), "部分完成：新增 2 张");
            Ok(Value::Null)
        }).unwrap();
        h.set_retry_payload(json!({ "secret_retry_blob": "x".repeat(100) }));
        let snap = wait_done(&reg, "manual-1");
        assert_eq!(snap.state, TaskState::Done);
        assert_eq!(snap.phase, "部分完成：新增 2 张", "外层默认收尾不得覆盖手动 partial 的阶段");
        assert_eq!(snap.result.as_ref().unwrap()["saved"], 2);
        assert!(snap.kind == "upload" && snap.context["batch_id"] == "b1");
        let json_val = snap.to_json();
        assert!(json_val.get("retry_payload").is_none(), "重试载荷绝不能随轮询下发");
        assert!(!json_val.to_string().contains("secret_retry_blob"));
        assert!(reg.retry_payload("manual-1").is_some(), "服务端应保留重试载荷供一键重试");
    }
}
