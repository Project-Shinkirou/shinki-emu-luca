//! Host task (`TASK`) contract and scheduler framework.
//!
//! The numeric task id of a `TASK` record indexes the ordered `_task` name
//! table stored in the script package (1-based, names shaped `task::<Name>`).
//! An executable's engine profile advertises the same task names. After the
//! flag-dependent fixed words the operand carries:
//!
//! ```text
//! u16 task_id                    (always present when the record has >= 2 bytes)
//! u16 result_variable            (present when the record has >= 4 bytes)
//! u8  arguments[...]             (task-specific remainder, kept verbatim)
//! ```
//!
//! The scheduler owns registered host handlers by task id, starts a task,
//! ticks it once per host frame, and on completion writes the result into the
//! request's result variable and acknowledges the VM. Unknown or unregistered
//! task ids are counted and completed immediately with result zero so a script
//! can never hang on a missing handler.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Seek};

use crate::error::LucaError;
use crate::exe::EngineProfile;
use crate::pak::Pak;
use crate::script::OwnedInstruction;
use crate::script::opcode::Sem;
use crate::script::profile::ScriptProfile;
use crate::vm::exec::Vm;
use crate::vm::state::{fixed_body, split_expression};

/// Prefix of every `_task` table entry.
pub const TASK_NAME_PREFIX: &str = "task::";
/// Name of the script entry that maps task ids to task names.
pub const TASK_TABLE_ENTRY: &str = "_task";
/// Result-variable word observed as the "no writeback" sentinel.
pub const NO_TASK_RESULT_VARIABLE: u16 = 0xFFFF;
/// Longest task name accepted from `_task`.
const MAX_TASK_NAME: usize = 96;
/// Largest task id accepted through a 16-bit table index.
pub const MAX_TASK_ID: usize = u16::MAX as usize;
/// Upper bound of a configured compatibility task delay in 60 Hz ticks.
pub const MAX_TASK_TICKS: u32 = 600;

/// Engine task families whose behavior is implemented by the core.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum EngineTask {
    BootLogo,
    TitleMenu,
    MessageWin,
    SelectWin,
    MessageLog,
    LogVoice,
}

impl EngineTask {
    pub const ALL: [Self; 6] = [
        Self::BootLogo,
        Self::TitleMenu,
        Self::MessageWin,
        Self::SelectWin,
        Self::MessageLog,
        Self::LogVoice,
    ];

    /// Recognize an engine task family from its registered task name.
    pub fn of_name(name: &str) -> Option<Self> {
        let bare = name.strip_prefix(TASK_NAME_PREFIX).unwrap_or(name);
        if bare.eq_ignore_ascii_case("BootLogo") {
            Some(Self::BootLogo)
        } else if bare.eq_ignore_ascii_case("TitleMenu") {
            Some(Self::TitleMenu)
        } else if bare.eq_ignore_ascii_case("MessageWin") {
            Some(Self::MessageWin)
        } else if bare.eq_ignore_ascii_case("SelectWin") {
            Some(Self::SelectWin)
        } else if bare.eq_ignore_ascii_case("MessageLog")
            || bare.eq_ignore_ascii_case("BackLog")
        {
            Some(Self::MessageLog)
        } else if bare.eq_ignore_ascii_case("LogVoice") {
            Some(Self::LogVoice)
        } else {
            None
        }
    }

    /// Short diagnostic label of the engine task family.
    pub fn label(self) -> &'static str {
        match self {
            Self::BootLogo => "boot_logo",
            Self::TitleMenu => "title_menu",
            Self::MessageWin => "message_win",
            Self::SelectWin => "select_win",
            Self::MessageLog => "message_log",
            Self::LogVoice => "log_voice",
        }
    }
}

/// Completion timing supplied to the registered engine task handlers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EngineTaskTicks {
    pub boot_logo: u32,
    pub title_menu: u32,
    pub message_win: u32,
    pub select_win: u32,
    pub message_log: u32,
    pub log_voice: u32,
}

impl EngineTaskTicks {
    pub fn ticks(self, task: EngineTask) -> u32 {
        match task {
            EngineTask::BootLogo => self.boot_logo,
            EngineTask::TitleMenu => self.title_menu,
            EngineTask::MessageWin => self.message_win,
            EngineTask::SelectWin => self.select_win,
            EngineTask::MessageLog => self.message_log,
            EngineTask::LogVoice => self.log_voice,
        }
    }

    pub fn with(mut self, task: EngineTask, ticks: u32) -> Self {
        match task {
            EngineTask::BootLogo => self.boot_logo = ticks,
            EngineTask::TitleMenu => self.title_menu = ticks,
            EngineTask::MessageWin => self.message_win = ticks,
            EngineTask::SelectWin => self.select_win = ticks,
            EngineTask::MessageLog => self.message_log = ticks,
            EngineTask::LogVoice => self.log_voice = ticks,
        }
        self
    }
}

/// One configured compatibility completion for a game-specific task id.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TaskCompatEntry {
    pub result: i32,
    pub ticks: u32,
}

/// Configurable compatibility entries for tasks without a built-in handler.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskCompatConfig {
    pub entries: BTreeMap<u16, TaskCompatEntry>,
}

impl TaskCompatConfig {
    pub fn get(&self, id: u16) -> Option<&TaskCompatEntry> {
        self.entries.get(&id)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Classification of one task id reported by the dispatcher and flow probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskDisposition {
    Implemented(EngineTask),
    Compat,
    Unsupported,
}

impl TaskDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Implemented(_) => "implemented",
            Self::Compat => "compat",
            Self::Unsupported => "unsupported",
        }
    }

    pub fn report_label(self) -> String {
        match self {
            Self::Implemented(task) => format!("implemented:{}", task.label()),
            Self::Compat => "compat".to_string(),
            Self::Unsupported => "unsupported".to_string(),
        }
    }
}

/// Disposition of a task id under the package table, engine profile and compat
/// configuration.
pub fn disposition(
    id: u16,
    table: &TaskTable,
    profile: Option<&EngineProfile>,
    compat: &TaskCompatConfig,
) -> TaskDisposition {
    let Some(name) = table.name(id) else {
        return TaskDisposition::Unsupported;
    };
    if profile.is_some_and(|engine| !engine.has_task(name)) {
        return TaskDisposition::Unsupported;
    }
    if let Some(task) = EngineTask::of_name(name) {
        return TaskDisposition::Implemented(task);
    }
    if compat.get(id).is_some() {
        return TaskDisposition::Compat;
    }
    TaskDisposition::Unsupported
}

/// Ordered `_task` name table; index `id - 1` names task id `id`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskTable {
    names: Vec<String>,
}

impl TaskTable {
    /// Parse the NUL-terminated `task::<Name>` sequence of a `_task` entry.
    pub fn parse(bytes: &[u8]) -> Result<Self, LucaError> {
        if bytes.is_empty() {
            return Err(LucaError::Invalid(
                "task table entry is empty".to_string(),
            ));
        }
        let mut names = Vec::new();
        let mut at = 0usize;
        while at < bytes.len() {
            let tail = bytes
                .get(at..)
                .ok_or_else(|| LucaError::Invalid("task table ends past its entry".to_string()))?;
            let limit = tail.len().min(MAX_TASK_NAME + 1 + TASK_NAME_PREFIX.len());
            let end = tail[..limit]
                .iter()
                .position(|byte| *byte == 0)
                .ok_or_else(|| {
                    LucaError::Invalid("task table name is not NUL terminated".to_string())
                })?;
            let text = std::str::from_utf8(&tail[..end])
                .map_err(|_| LucaError::Invalid("task table name is not UTF-8".to_string()))?;
            let bare = text.strip_prefix(TASK_NAME_PREFIX).ok_or_else(|| {
                LucaError::Invalid("task table name lacks the task:: prefix".to_string())
            })?;
            if bare.is_empty()
                || bare.len() > MAX_TASK_NAME
                || !bare
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                || !bare
                    .as_bytes()
                    .first()
                    .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
            {
                return Err(LucaError::Invalid(
                    "task table name is not an identifier".to_string(),
                ));
            }
            names.push(bare.to_owned());
            at = at
                .checked_add(end + 1)
                .ok_or_else(|| LucaError::Invalid("task table offset overflows".to_string()))?;
        }
        if names.is_empty() {
            return Err(LucaError::Invalid(
                "task table has no names".to_string(),
            ));
        }
        Ok(Self { names })
    }

    /// Number of named tasks; valid ids are `1..=len()`.
    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Bare names in id order (without the `task::` prefix).
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Name of the 1-based task id.
    pub fn name(&self, id: u16) -> Option<&str> {
        let index = usize::from(id).checked_sub(1)?;
        self.names.get(index).map(String::as_str)
    }

    /// 1-based id of a task name; accepts both `Name` and `task::Name`.
    pub fn id(&self, name: &str) -> Option<u16> {
        let bare = name.strip_prefix(TASK_NAME_PREFIX).unwrap_or(name);
        self.names
            .iter()
            .position(|entry| entry == bare)
            .and_then(|index| u16::try_from(index + 1).ok())
    }

    /// Table names absent from an executable's engine profile, sorted.
    pub fn unprofiled(&self, profile: &EngineProfile) -> Vec<String> {
        let mut missing: Vec<String> = self
            .names
            .iter()
            .filter(|name| !profile.has_task(name))
            .cloned()
            .collect();
        missing.sort();
        missing
    }

    /// Parse the `_task` entry of a package when it carries one.
    pub fn from_package<R: Read + Seek>(pak: &Pak<R>) -> Result<Option<Self>, LucaError> {
        for entry in 0..pak.entry_count() {
            if pak
                .entry_name(entry)
                .is_some_and(|name| name.eq_ignore_ascii_case(TASK_TABLE_ENTRY))
            {
                let bytes = pak.entry_bytes(entry)?;
                return Self::parse(&bytes).map(Some);
            }
        }
        Ok(None)
    }
}

/// One decoded `TASK` operand after its flag-dependent fixed words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRequest {
    /// 1-based task id, or zero when the operand is too short to carry one.
    pub id: u16,
    /// Whether the operand carried a task id word at all.
    pub has_id: bool,
    /// Raw result-variable word when the record has at least four body bytes.
    pub result_variable: Option<u16>,
    /// Task-specific remainder bytes, retained verbatim.
    pub arguments: Vec<u8>,
}

impl TaskRequest {
    /// Frame a task body: `id`, optional result variable, remaining arguments.
    pub fn from_body(body: &[u8]) -> Self {
        let Some((head, rest)) = body.split_at_checked(2) else {
            return Self {
                id: 0,
                has_id: false,
                result_variable: None,
                arguments: body.to_vec(),
            };
        };
        let id = u16::from_le_bytes([head[0], head[1]]);
        let Some((variable, rest)) = rest.split_at_checked(2) else {
            return Self {
                id,
                has_id: true,
                result_variable: None,
                arguments: Vec::new(),
            };
        };
        let result_variable = Some(u16::from_le_bytes([variable[0], variable[1]]));
        Self {
            id,
            has_id: true,
            result_variable,
            arguments: rest.to_vec(),
        }
    }

    /// Result variable that receives the completion value, if any.
    ///
    /// The `0xFFFF` word observed across both references is treated as a
    /// no-writeback sentinel rather than a variable selector.
    pub fn result_variable(&self) -> Option<u16> {
        self.result_variable
            .filter(|variable| *variable != NO_TASK_RESULT_VARIABLE)
    }
}

/// Decode the operand bytes of a `TASK` record (including its fixed words).
pub fn decode_operand(flag: u8, params: &[u8]) -> Result<TaskRequest, LucaError> {
    let fixed_words = match flag {
        0 => 0usize,
        1 => 1,
        2 | 3 => 2,
        other => {
            return Err(LucaError::Invalid(format!(
                "TASK flag {other} is outside the recorded range"
            )));
        }
    };
    let fixed_bytes = fixed_words * 2;
    let body = params.get(fixed_bytes..).ok_or_else(|| {
        LucaError::Invalid(format!(
            "TASK record needs {fixed_bytes} fixed bytes, {} present",
            params.len()
        ))
    })?;
    Ok(TaskRequest::from_body(body))
}

/// Progress reported by a host task handler for one tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskProgress {
    Running,
    Done(i32),
}

/// A host task implementation. One instance is registered per task id.
pub trait HostTask: Send {
    /// Called once when the request is first dispatched.
    fn start(&mut self, _request: &TaskRequest) {}

    /// Advance the task by one host tick.
    fn tick(&mut self, request: &TaskRequest) -> TaskProgress;
}

impl<F> HostTask for F
where
    F: FnMut(&TaskRequest) -> TaskProgress + Send,
{
    fn tick(&mut self, request: &TaskRequest) -> TaskProgress {
        self(request)
    }
}

/// Result of one scheduler dispatch or tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskUpdate {
    /// The handler is still running; the VM must stay suspended on the task.
    Running { id: u16 },
    /// The task finished; the result should be written and the VM resumed.
    Completed { id: u16, result: i32 },
}

/// Host task dispatcher bound to a `_task` name table.
pub struct TaskRegistry {
    table: TaskTable,
    handlers: BTreeMap<u16, Box<dyn HostTask>>,
    active: Vec<ActiveTask>,
    vm_bound: Option<u64>,
    next_token: u64,
    compat_configured: TaskCompatConfig,
    compat: BTreeMap<u16, usize>,
    compat_total: usize,
    unimplemented: BTreeMap<u16, usize>,
    unimplemented_total: usize,
    started: usize,
    completed: usize,
    ticks: usize,
}

#[derive(Clone, Debug)]
struct ActiveTask {
    token: u64,
    id: u16,
    request: TaskRequest,
    handler: bool,
    compat_remaining: Option<u32>,
    compat_result: i32,
}

struct TimedTask {
    total_ticks: u32,
    remaining: u32,
    result: i32,
}

impl TimedTask {
    fn new(total_ticks: u32, result: i32) -> Self {
        Self {
            total_ticks,
            remaining: total_ticks,
            result,
        }
    }
}

impl HostTask for TimedTask {
    fn start(&mut self, _request: &TaskRequest) {
        self.remaining = self.total_ticks;
    }

    fn tick(&mut self, _request: &TaskRequest) -> TaskProgress {
        if self.remaining == 0 {
            TaskProgress::Done(self.result)
        } else {
            self.remaining -= 1;
            TaskProgress::Running
        }
    }
}

impl TaskRegistry {
    pub fn new(table: TaskTable) -> Self {
        Self::with_compat(table, TaskCompatConfig::default())
    }

    pub fn with_compat(table: TaskTable, compat: TaskCompatConfig) -> Self {
        Self {
            table,
            handlers: BTreeMap::new(),
            active: Vec::new(),
            vm_bound: None,
            next_token: 1,
            compat_configured: compat,
            compat: BTreeMap::new(),
            compat_total: 0,
            unimplemented: BTreeMap::new(),
            unimplemented_total: 0,
            started: 0,
            completed: 0,
            ticks: 0,
        }
    }

    pub fn table(&self) -> &TaskTable {
        &self.table
    }

    /// Register a handler under a task name listed by the table.
    pub fn register<H>(&mut self, name: &str, handler: H) -> Result<u16, LucaError>
    where
        H: HostTask + 'static,
    {
        let id = self.table.id(name).ok_or_else(|| {
            LucaError::Invalid(format!("task table does not list {name:?}"))
        })?;
        self.handlers.insert(id, Box::new(handler));
        Ok(id)
    }

    /// Register a handler under a task name the executable profile advertises
    /// and the package table lists.
    pub fn register_with_profile<H>(
        &mut self,
        profile: &EngineProfile,
        name: &str,
        handler: H,
    ) -> Result<u16, LucaError>
    where
        H: HostTask + 'static,
    {
        let bare = name.strip_prefix(TASK_NAME_PREFIX).unwrap_or(name);
        if !profile.has_task(bare) {
            return Err(LucaError::Invalid(format!(
                "engine profile does not advertise task {bare:?}"
            )));
        }
        self.register(bare, handler)
    }

    /// Register a handler for an explicit 1-based table id.
    pub fn register_id(&mut self, id: u16, handler: Box<dyn HostTask>) -> Result<(), LucaError> {
        if self.table.name(id).is_none() {
            return Err(LucaError::Invalid(format!(
                "task id {id} is outside the table"
            )));
        }
        self.handlers.insert(id, handler);
        Ok(())
    }

    /// Register a bounded handler for every engine task family the package
    /// table names and the executable profile advertises (or every matching
    /// table name when no profile is supplied).
    pub fn register_engine_tasks(
        &mut self,
        profile: Option<&EngineProfile>,
        ticks: &EngineTaskTicks,
    ) -> usize {
        let mut registered = 0usize;
        let names: Vec<String> = self.table.names().to_vec();
        for name in names {
            let Some(kind) = EngineTask::of_name(&name) else {
                continue;
            };
            if let Some(engine) = profile
                && !engine.has_task(&name)
            {
                continue;
            }
            let handler = TimedTask::new(ticks.ticks(kind).min(MAX_TASK_TICKS), 0);
            let result = match profile {
                Some(engine) => self.register_with_profile(engine, &name, handler),
                None => self.register(&name, handler),
            };
            if result.is_ok() {
                registered += 1;
            }
        }
        registered
    }

    pub fn has_handler(&self, id: u16) -> bool {
        self.handlers.contains_key(&id)
    }

    pub fn registered_handlers(&self) -> usize {
        self.handlers.len()
    }

    pub fn active(&self) -> Option<u16> {
        self.active.last().map(|task| task.id)
    }

    /// Every currently active task id in start order (concurrent/nested tasks).
    pub fn active_tasks(&self) -> Vec<u16> {
        self.active.iter().map(|task| task.id).collect()
    }

    /// Unimplemented task hits by id.
    pub fn unimplemented(&self) -> &BTreeMap<u16, usize> {
        &self.unimplemented
    }

    pub fn unimplemented_total(&self) -> usize {
        self.unimplemented_total
    }

    /// Compatibility-handled task hits by id.
    pub fn compat(&self) -> &BTreeMap<u16, usize> {
        &self.compat
    }

    pub fn compat_total(&self) -> usize {
        self.compat_total
    }

    pub fn started(&self) -> usize {
        self.started
    }

    pub fn completed(&self) -> usize {
        self.completed
    }

    pub fn ticks(&self) -> usize {
        self.ticks
    }

    /// Forget active tasks and the VM binding without touching the counters;
    /// used when the VM restarts.
    pub fn reset(&mut self) {
        self.active.clear();
        self.vm_bound = None;
    }

    /// Dispatch a new task request: start its handler or complete immediately
    /// when no handler or compatibility entry is registered for the id.
    pub fn start(&mut self, request: &TaskRequest) -> TaskUpdate {
        self.dispatch_new(request)
    }

    /// Advance one matching active task, or start the request when it is not
    /// active yet.
    pub fn tick(&mut self, request: &TaskRequest) -> TaskUpdate {
        if let Some(index) = self
            .active
            .iter()
            .position(|task| task.id == request.id && task.request == *request)
        {
            self.tick_existing(index)
        } else {
            self.dispatch_new(request)
        }
    }

    /// Advance every active task once (concurrent or nested dispatch).
    pub fn tick_active(&mut self) -> Vec<TaskUpdate> {
        let mut updates = Vec::new();
        let tokens: Vec<u64> = self.active.iter().map(|task| task.token).collect();
        for token in tokens {
            if let Some(index) = self.active.iter().position(|task| task.token == token) {
                updates.push(self.tick_existing(index));
            }
        }
        updates
    }

    /// Feed one host tick to the VM's pending `TASK`.
    ///
    /// Returns `true` once the task completed and the VM was acknowledged (the
    /// next `Vm::step` continues after the record), or `false` while the task
    /// is still running and the VM must remain suspended.
    pub fn poll_vm(&mut self, vm: &mut Vm) -> Result<bool, LucaError> {
        let Some(request) = vm.pending_task().cloned() else {
            return Err(LucaError::Invalid(
                "no task is suspended in the VM".to_string(),
            ));
        };
        let update = if let Some(token) = self.vm_bound {
            if let Some(index) = self.active.iter().position(|task| task.token == token) {
                self.tick_existing(index)
            } else {
                self.vm_bound = None;
                self.start_bound(&request)
            }
        } else {
            self.start_bound(&request)
        };
        match update {
            TaskUpdate::Running { .. } => Ok(false),
            TaskUpdate::Completed { result, .. } => {
                self.vm_bound = None;
                vm.finish_pending_task(Some(result))?;
                Ok(true)
            }
        }
    }

    fn start_bound(&mut self, request: &TaskRequest) -> TaskUpdate {
        let update = self.dispatch_new(request);
        if matches!(update, TaskUpdate::Running { .. }) {
            self.vm_bound = self.active.last().map(|task| task.token);
        }
        update
    }

    fn dispatch_new(&mut self, request: &TaskRequest) -> TaskUpdate {
        let id = request.id;
        self.started += 1;
        if self.handlers.contains_key(&id) {
            let progress = {
                let handler = self
                    .handlers
                    .get_mut(&id)
                    .expect("handler presence checked above");
                handler.start(request);
                handler.tick(request)
            };
            self.ticks += 1;
            match progress {
                TaskProgress::Running => {
                    self.push_active(request, true, None, 0);
                    TaskUpdate::Running { id }
                }
                TaskProgress::Done(result) => {
                    self.completed += 1;
                    TaskUpdate::Completed { id, result }
                }
            }
        } else if let Some(compat) = self.compat_configured.get(id).copied() {
            *self.compat.entry(id).or_insert(0) += 1;
            self.compat_total += 1;
            if compat.ticks == 0 {
                self.completed += 1;
                TaskUpdate::Completed {
                    id,
                    result: compat.result,
                }
            } else {
                self.push_active(request, false, Some(compat.ticks), compat.result);
                TaskUpdate::Running { id }
            }
        } else {
            *self.unimplemented.entry(id).or_insert(0) += 1;
            self.unimplemented_total += 1;
            self.completed += 1;
            TaskUpdate::Completed { id, result: 0 }
        }
    }

    fn push_active(
        &mut self,
        request: &TaskRequest,
        handler: bool,
        compat_remaining: Option<u32>,
        compat_result: i32,
    ) {
        let token = self.next_token;
        self.next_token = self.next_token.wrapping_add(1).max(1);
        self.active.push(ActiveTask {
            token,
            id: request.id,
            request: request.clone(),
            handler,
            compat_remaining,
            compat_result,
        });
    }

    fn tick_existing(&mut self, index: usize) -> TaskUpdate {
        let (id, request, handler, compat_remaining, compat_result) = {
            let task = &self.active[index];
            (
                task.id,
                task.request.clone(),
                task.handler,
                task.compat_remaining,
                task.compat_result,
            )
        };
        if handler {
            let progress = match self.handlers.get_mut(&id) {
                Some(handler) => handler.tick(&request),
                None => TaskProgress::Done(0),
            };
            self.ticks += 1;
            match progress {
                TaskProgress::Running => TaskUpdate::Running { id },
                TaskProgress::Done(result) => {
                    self.active.remove(index);
                    self.completed += 1;
                    TaskUpdate::Completed { id, result }
                }
            }
        } else {
            self.ticks += 1;
            let remaining = compat_remaining.unwrap_or(0);
            if remaining <= 1 {
                self.active.remove(index);
                self.completed += 1;
                TaskUpdate::Completed {
                    id,
                    result: compat_result,
                }
            } else {
                self.active[index].compat_remaining = Some(remaining - 1);
                TaskUpdate::Running { id }
            }
        }
    }
}

/// Aggregate result of counting `TASK` records in one package.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskScan {
    /// Entries that decoded as instruction chains.
    pub scripts: usize,
    /// Entries that did not decode as scripts.
    pub undecodable: usize,
    /// `TASK` records whose operand could not be framed at all.
    pub malformed: usize,
    /// `TASK` records shorter than a task-id word.
    pub without_id: usize,
    /// `TASK` records carrying a result-variable word.
    pub with_result_variable: usize,
    /// `TASK` records without a result-variable word.
    pub without_result_variable: usize,
    /// Hits per task id.
    pub hits: BTreeMap<u16, usize>,
}

impl TaskScan {
    pub fn total_hits(&self) -> usize {
        self.hits.values().sum()
    }

    pub fn distinct_ids(&self) -> usize {
        self.hits.len()
    }

    /// Task ids with hits that the table does not name, sorted.
    pub fn unknown_ids(&self, table: &TaskTable) -> Vec<u16> {
        self.hits
            .keys()
            .copied()
            .filter(|id| table.name(*id).is_none())
            .collect()
    }
}

/// Count `TASK` records per task id across all script entries of a package.
pub fn scan_package<R: Read + Seek>(pak: &Pak<R>, profile: &ScriptProfile) -> TaskScan {
    let mut scan = TaskScan::default();
    for entry in 0..pak.entry_count() {
        let Ok(bytes) = pak.entry_bytes(entry) else {
            scan.undecodable += 1;
            continue;
        };
        let Ok(script) = crate::script::decode(&bytes) else {
            scan.undecodable += 1;
            continue;
        };
        scan.scripts += 1;
        for instruction in script.instructions() {
            if profile.semantic(instruction.opcode) != Some(Sem::Task) {
                continue;
            }
            match decode_operand(instruction.flag, &instruction.params) {
                Ok(request) => {
                    if request.has_id {
                        *scan.hits.entry(request.id).or_insert(0) += 1;
                    } else {
                        scan.without_id += 1;
                    }
                    if request.result_variable.is_some() {
                        scan.with_result_variable += 1;
                    } else {
                        scan.without_result_variable += 1;
                    }
                }
                Err(_) => scan.malformed += 1,
            }
        }
    }
    scan
}

/// Merge scans from several packages that share one task table.
pub fn merge_scans(scans: &[TaskScan]) -> TaskScan {
    let mut merged = TaskScan::default();
    for scan in scans {
        merged.scripts += scan.scripts;
        merged.undecodable += scan.undecodable;
        merged.malformed += scan.malformed;
        merged.without_id += scan.without_id;
        merged.with_result_variable += scan.with_result_variable;
        merged.without_result_variable += scan.without_result_variable;
        for (id, count) in &scan.hits {
            *merged.hits.entry(*id).or_insert(0) += count;
        }
    }
    merged
}

/// Distinct task ids observed in hits.
pub fn observed_ids(scan: &TaskScan) -> BTreeSet<u16> {
    scan.hits.keys().copied().collect()
}

/// Measured forms of one task id across the scanned scripts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskUsage {
    pub mainline_hits: usize,
    pub total_hits: usize,
    pub flags: BTreeMap<u8, usize>,
    pub result_variables: BTreeMap<Option<u16>, usize>,
    pub argument_lengths: BTreeMap<usize, usize>,
}

impl TaskUsage {
    fn merge(&mut self, other: &TaskUsage) {
        self.mainline_hits += other.mainline_hits;
        self.total_hits += other.total_hits;
        for (flag, count) in &other.flags {
            *self.flags.entry(*flag).or_insert(0) += count;
        }
        for (variable, count) in &other.result_variables {
            *self.result_variables.entry(*variable).or_insert(0) += count;
        }
        for (length, count) in &other.argument_lengths {
            *self.argument_lengths.entry(*length).or_insert(0) += count;
        }
    }
}

/// One observed task id with its disposition and measured usage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskFlowEntry {
    pub id: u16,
    pub name: Option<String>,
    pub disposition: TaskDisposition,
    pub usage: TaskUsage,
}

impl TaskFlowEntry {
    /// Stable diagnostic line for the probe report.
    pub fn report_line(&self) -> String {
        format!(
            "flow_task id={} name={} status={} mainline_hits={} total_hits={} flags=[{}] result_vars=[{}] arg_lens=[{}]",
            self.id,
            self.name.as_deref().unwrap_or("unknown"),
            self.disposition.report_label(),
            self.usage.mainline_hits,
            self.usage.total_hits,
            format_count_map(&self.usage.flags),
            format_result_map(&self.usage.result_variables),
            format_count_map(&self.usage.argument_lengths),
        )
    }
}

fn format_count_map<K: ToString>(map: &BTreeMap<K, usize>) -> String {
    map.iter()
        .map(|(key, count)| format!("{}:{count}", key.to_string()))
        .collect::<Vec<_>>()
        .join(",")
}

fn format_result_map(map: &BTreeMap<Option<u16>, usize>) -> String {
    map.iter()
        .map(|(key, count)| {
            let label = key.map_or_else(|| "-".to_string(), |value| value.to_string());
            format!("{label}:{count}")
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// Aggregate result of mainline flow scanning for one or more packages.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskFlowReport {
    pub packages: usize,
    pub scripts: usize,
    pub undecodable: usize,
    pub malformed: usize,
    pub without_id: usize,
    pub mainline_scripts: usize,
    pub mainline_hits: usize,
    pub total_hits: usize,
    pub distinct_ids: usize,
    pub implemented_ids: usize,
    pub compat_ids: usize,
    pub unsupported_ids: usize,
    pub unclassified: usize,
    pub flow_errors: usize,
    pub unresolved_refs: usize,
    pub table_tasks: usize,
    pub root_found: bool,
    pub entries: Vec<TaskFlowEntry>,
}

impl TaskFlowReport {
    /// Deterministic summary line used by the probe and baseline tests.
    pub fn summary(&self) -> String {
        format!(
            "summary packages={} scripts={} mainline_scripts={} mainline_hits={} total_hits={} distinct_ids={} table_tasks={} implemented_ids={} compat_ids={} unsupported_ids={} unclassified={} malformed={} without_id={} flow_errors={} unresolved_refs={} root={} hash={:016x}",
            self.packages,
            self.scripts,
            self.mainline_scripts,
            self.mainline_hits,
            self.total_hits,
            self.distinct_ids,
            self.table_tasks,
            self.implemented_ids,
            self.compat_ids,
            self.unsupported_ids,
            self.unclassified,
            self.malformed,
            self.without_id,
            self.flow_errors,
            self.unresolved_refs,
            if self.root_found { "found" } else { "none" },
            self.flow_hash(),
        )
    }

    /// Stability hash over every entry's classification and measured forms.
    pub fn flow_hash(&self) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        fn feed(hash: &mut u64, bytes: &[u8]) {
            for byte in bytes {
                *hash ^= u64::from(*byte);
                *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        fn feed_count<K: ToString>(hash: &mut u64, map: &BTreeMap<K, usize>) {
            feed(hash, &(map.len() as u32).to_le_bytes());
            for (key, count) in map {
                feed(hash, key.to_string().as_bytes());
                feed(hash, &(*count as u64).to_le_bytes());
            }
        }
        for entry in &self.entries {
            feed(&mut hash, &entry.id.to_le_bytes());
            feed(&mut hash, entry.disposition.as_str().as_bytes());
            if let TaskDisposition::Implemented(task) = entry.disposition {
                feed(&mut hash, task.label().as_bytes());
            }
            feed(&mut hash, entry.name.as_deref().unwrap_or("").as_bytes());
            feed(
                &mut hash,
                &(entry.usage.mainline_hits as u64).to_le_bytes(),
            );
            feed(&mut hash, &(entry.usage.total_hits as u64).to_le_bytes());
            feed_count(&mut hash, &entry.usage.flags);
            feed(&mut hash, &(entry.usage.result_variables.len() as u32).to_le_bytes());
            for (key, count) in &entry.usage.result_variables {
                feed(
                    &mut hash,
                    key.map_or_else(|| "-".to_string(), |value| value.to_string())
                        .as_bytes(),
                );
                feed(&mut hash, &(*count as u64).to_le_bytes());
            }
            feed_count(&mut hash, &entry.usage.argument_lengths);
        }
        hash
    }
}

#[derive(Clone, Debug)]
struct FlowHit {
    id: u16,
    flag: u8,
    result_variable: Option<u16>,
    argument_len: usize,
}

#[derive(Clone, Debug)]
struct FlowScript {
    index: u64,
    name: Option<String>,
    startup: bool,
    references: BTreeSet<String>,
    hits: Vec<FlowHit>,
    malformed_hits: usize,
    without_id_hits: usize,
}

/// Collects script entries of one package for mainline flow analysis.
#[derive(Clone, Debug, Default)]
pub struct TaskFlowCollector {
    scripts: Vec<FlowScript>,
    undecodable: usize,
    malformed: usize,
    without_id: usize,
    flow_errors: usize,
    next_index: u64,
}

impl TaskFlowCollector {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode and index every entry of `pak` as scripts when possible.
    pub fn add_package<R: Read + Seek>(&mut self, pak: &Pak<R>, profile: &ScriptProfile) {
        for entry in 0..pak.entry_count() {
            let name = pak.entry_name(entry);
            match pak.entry_bytes(entry) {
                Ok(bytes) => self.add_script(name, &bytes, profile),
                Err(_) => self.undecodable += 1,
            }
        }
    }

    /// Decode one already-read entry and record its references and task hits.
    pub fn add_script(&mut self, name: Option<&str>, bytes: &[u8], profile: &ScriptProfile) {
        let Ok(decoded) = crate::script::decode(bytes) else {
            self.undecodable += 1;
            return;
        };
        let index = self.next_index;
        self.next_index = self.next_index.wrapping_add(1);
        let instructions = decoded.instructions();
        let startup = instructions
            .iter()
            .take(8)
            .any(|instruction| profile.semantic(instruction.opcode) == Some(Sem::StartupBegin));
        let mut references = BTreeSet::new();
        let mut hits = Vec::new();
        let mut malformed_hits = 0usize;
        let mut without_id_hits = 0usize;
        for instruction in instructions {
            let semantic = profile.semantic(instruction.opcode);
            match semantic {
                Some(Sem::Task) => match decode_operand(instruction.flag, &instruction.params) {
                    Ok(request) => {
                        if request.has_id {
                            hits.push(FlowHit {
                                id: request.id,
                                flag: instruction.flag,
                                result_variable: request.result_variable,
                                argument_len: request.arguments.len(),
                            });
                        } else {
                            self.without_id += 1;
                            without_id_hits += 1;
                        }
                    }
                    Err(_) => {
                        self.malformed += 1;
                        malformed_hits += 1;
                    }
                },
                Some(Sem::Jump) | Some(Sem::Farcall) => {
                    let semantic = semantic.expect("matched jump semantics");
                    match script_reference(instruction, semantic) {
                        Ok(Some(reference)) => {
                            references.insert(reference);
                        }
                        Ok(None) => {}
                        Err(_) => self.flow_errors += 1,
                    }
                }
                _ => {}
            }
        }
        self.scripts.push(FlowScript {
            index,
            name: name
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
            startup,
            references,
            hits,
            malformed_hits,
            without_id_hits,
        });
    }

    /// Resolve the mainline root and classify every observed task id.
    pub fn finish(
        self,
        table: &TaskTable,
        profile: Option<&EngineProfile>,
        compat: &TaskCompatConfig,
    ) -> TaskFlowReport {
        let mut order: Vec<usize> = (0..self.scripts.len()).collect();
        order.sort_by(|&left, &right| {
            let a = &self.scripts[left];
            let b = &self.scripts[right];
            match (&a.name, &b.name) {
                (Some(a_name), Some(b_name)) => {
                    a_name.cmp(b_name).then(a.index.cmp(&b.index))
                }
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => a.index.cmp(&b.index),
            }
        });
        let mut by_name: BTreeMap<String, usize> = BTreeMap::new();
        for &position in &order {
            if let Some(name) = &self.scripts[position].name {
                by_name.entry(name.clone()).or_insert(position);
            }
        }
        let mut startup_fallback = None;
        let mut root = None;
        for &position in &order {
            let script = &self.scripts[position];
            if script.startup {
                if script
                    .references
                    .iter()
                    .all(|name| by_name.contains_key(name))
                {
                    root = Some(position);
                    break;
                }
                if startup_fallback.is_none() {
                    startup_fallback = Some(position);
                }
            }
        }
        let root = root.or(startup_fallback).or_else(|| order.first().copied());

        let mut unresolved_refs = 0usize;
        for script in &self.scripts {
            unresolved_refs += script
                .references
                .iter()
                .filter(|name| !by_name.contains_key(*name))
                .count();
        }

        let mut reachable: BTreeSet<usize> = BTreeSet::new();
        if let Some(root) = root {
            let mut pending = std::collections::VecDeque::new();
            pending.push_back(root);
            while let Some(position) = pending.pop_front() {
                if !reachable.insert(position) {
                    continue;
                }
                for name in &self.scripts[position].references {
                    if let Some(&target) = by_name.get(name)
                        && !reachable.contains(&target)
                    {
                        pending.push_back(target);
                    }
                }
            }
        }

        let mut usage: BTreeMap<u16, TaskUsage> = BTreeMap::new();
        let mut unclassified = 0usize;
        for (position, script) in self.scripts.iter().enumerate() {
            let mainline = reachable.contains(&position);
            if mainline {
                unclassified += script.malformed_hits + script.without_id_hits;
            }
            for hit in &script.hits {
                let entry = usage.entry(hit.id).or_default();
                entry.total_hits += 1;
                if mainline {
                    entry.mainline_hits += 1;
                }
                *entry.flags.entry(hit.flag).or_insert(0) += 1;
                *entry
                    .result_variables
                    .entry(hit.result_variable)
                    .or_insert(0) += 1;
                *entry
                    .argument_lengths
                    .entry(hit.argument_len)
                    .or_insert(0) += 1;
            }
        }

        let mut report = TaskFlowReport {
            packages: 1,
            scripts: self.scripts.len(),
            undecodable: self.undecodable,
            malformed: self.malformed,
            without_id: self.without_id,
            mainline_scripts: reachable.len(),
            mainline_hits: 0,
            total_hits: 0,
            distinct_ids: 0,
            implemented_ids: 0,
            compat_ids: 0,
            unsupported_ids: 0,
            unclassified,
            flow_errors: self.flow_errors,
            unresolved_refs,
            table_tasks: table.len(),
            root_found: root.is_some(),
            entries: Vec::new(),
        };
        for (id, usage) in usage {
            let disposition = disposition(id, table, profile, compat);
            report.mainline_hits += usage.mainline_hits;
            report.total_hits += usage.total_hits;
            match disposition {
                TaskDisposition::Implemented(_) => report.implemented_ids += 1,
                TaskDisposition::Compat => report.compat_ids += 1,
                TaskDisposition::Unsupported => report.unsupported_ids += 1,
            }
            report.entries.push(TaskFlowEntry {
                id,
                name: table.name(id).map(str::to_owned),
                disposition,
                usage,
            });
        }
        report.distinct_ids = report.entries.len();
        report
    }
}

fn script_reference(
    instruction: &OwnedInstruction,
    semantic: Sem,
) -> Result<Option<String>, LucaError> {
    let body = fixed_body(instruction)?;
    let bytes = if semantic == Sem::Farcall {
        body.get(2..).ok_or_else(|| {
            LucaError::Invalid("FARCALL is shorter than its reserved word".to_string())
        })?
    } else {
        body
    };
    let Some((expression, _rest)) = split_expression(bytes)? else {
        return Ok(None);
    };
    if expression.is_empty() {
        return Ok(None);
    }
    let name = std::str::from_utf8(expression)
        .map_err(|_| LucaError::Invalid("script reference is not UTF-8".to_string()))?;
    Ok(Some(name.to_owned()))
}

/// Scan one script package and merge its report into the running totals.
pub fn scan_flow_package<R: Read + Seek>(
    pak: &Pak<R>,
    profile: &ScriptProfile,
    table: &TaskTable,
    engine: Option<&EngineProfile>,
    compat: &TaskCompatConfig,
) -> TaskFlowReport {
    let mut collector = TaskFlowCollector::new();
    collector.add_package(pak, profile);
    collector.finish(table, engine, compat)
}

/// Merge reports produced for several packages.
pub fn merge_flow_reports(reports: Vec<TaskFlowReport>) -> TaskFlowReport {
    let mut merged = TaskFlowReport::default();
    let mut entries: BTreeMap<u16, TaskFlowEntry> = BTreeMap::new();
    for report in reports {
        merged.packages += report.packages;
        merged.scripts += report.scripts;
        merged.undecodable += report.undecodable;
        merged.malformed += report.malformed;
        merged.without_id += report.without_id;
        merged.mainline_scripts += report.mainline_scripts;
        merged.mainline_hits += report.mainline_hits;
        merged.total_hits += report.total_hits;
        merged.unclassified += report.unclassified;
        merged.flow_errors += report.flow_errors;
        merged.unresolved_refs += report.unresolved_refs;
        merged.table_tasks = merged.table_tasks.max(report.table_tasks);
        merged.root_found |= report.root_found;
        for entry in report.entries {
            match entries.get_mut(&entry.id) {
                Some(existing) => {
                    existing.usage.merge(&entry.usage);
                    if existing.name.is_none() {
                        existing.name = entry.name;
                    }
                }
                None => {
                    entries.insert(entry.id, entry);
                }
            }
        }
    }
    merged.entries = entries.into_values().collect();
    merged.distinct_ids = merged.entries.len();
    merged.implemented_ids = 0;
    merged.compat_ids = 0;
    merged.unsupported_ids = 0;
    for entry in &merged.entries {
        match entry.disposition {
            TaskDisposition::Implemented(_) => merged.implemented_ids += 1,
            TaskDisposition::Compat => merged.compat_ids += 1,
            TaskDisposition::Unsupported => merged.unsupported_ids += 1,
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{Instr, script};
    use crate::script;
    use crate::vm::exec::StepOutcome;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingTask {
        remaining: usize,
        value: i32,
        started: Arc<AtomicUsize>,
    }

    impl HostTask for CountingTask {
        fn start(&mut self, _request: &TaskRequest) {
            self.started.fetch_add(1, Ordering::SeqCst);
        }

        fn tick(&mut self, _request: &TaskRequest) -> TaskProgress {
            if self.remaining == 0 {
                TaskProgress::Done(self.value)
            } else {
                self.remaining -= 1;
                TaskProgress::Running
            }
        }
    }

    #[test]
    fn task_table_maps_one_based_ids_and_validates_entries() {
        let table = TaskTable::parse(b"task::Alpha\0task::Beta\0").expect("table parses");
        assert_eq!(table.len(), 2);
        assert_eq!(table.names(), ["Alpha", "Beta"]);
        assert_eq!(table.name(0), None);
        assert_eq!(table.name(1), Some("Alpha"));
        assert_eq!(table.name(2), Some("Beta"));
        assert_eq!(table.name(3), None);
        assert_eq!(table.id("Beta"), Some(2));
        assert_eq!(table.id("task::Alpha"), Some(1));
        assert_eq!(table.id("task::Missing"), None);
        assert_eq!(table.id("alpha"), None);

        assert!(TaskTable::parse(b"").is_err());
        assert!(TaskTable::parse(b"Alpha\0").is_err());
        assert!(TaskTable::parse(b"task::Alpha\0\0").is_err());
        assert!(TaskTable::parse(b"task::\0").is_err());
        assert!(TaskTable::parse(b"task::Bad Name\0").is_err());
        assert!(TaskTable::parse(b"task::Alpha").is_err());
        assert!(TaskTable::parse(&[0xff, 0x00]).is_err());
    }

    #[test]
    fn task_operand_frames_id_result_variable_and_arguments() {
        let missing = TaskRequest::from_body(&[0x01]);
        assert!(!missing.has_id);
        assert_eq!(missing.id, 0);
        assert_eq!(missing.result_variable, None);
        assert_eq!(missing.arguments, [0x01]);

        let id_only = TaskRequest::from_body(&[0x03, 0x00]);
        assert!(id_only.has_id);
        assert_eq!(id_only.id, 3);
        assert_eq!(id_only.result_variable, None);
        assert_eq!(id_only.result_variable(), None);
        assert!(id_only.arguments.is_empty());

        let with_result = TaskRequest::from_body(&[0x35, 0x00, 0xa1, 0x17, 0x97, 0x01]);
        assert!(with_result.has_id);
        assert_eq!(with_result.id, 0x35);
        assert_eq!(with_result.result_variable, Some(0x17a1));
        assert_eq!(with_result.result_variable(), Some(6049));
        assert_eq!(with_result.arguments, [0x97, 0x01]);

        let sentinel = TaskRequest::from_body(&[0x05, 0x00, 0xff, 0xff, 0x2a]);
        assert_eq!(sentinel.result_variable, Some(NO_TASK_RESULT_VARIABLE));
        assert_eq!(sentinel.result_variable(), None);
        assert_eq!(sentinel.arguments, [0x2a]);

        // Fixed words precede the body: flag 1 strips one word, flag 3 strips two.
        let flagged = decode_operand(1, &[0xaa, 0xbb, 0x02, 0x00, 0x71, 0x17])
            .expect("flag 1 operand frames");
        assert_eq!(flagged.id, 2);
        assert_eq!(flagged.result_variable(), Some(0x1771));
        let flagged = decode_operand(3, &[0xaa, 0xbb, 0xcc, 0xdd, 0x04, 0x00, 0x00, 0x00, 0xff, 0xff])
            .expect("flag 3 operand frames");
        assert_eq!(flagged.id, 4);
        assert_eq!(flagged.result_variable, Some(0));
        assert_eq!(flagged.result_variable(), Some(0));
        assert_eq!(flagged.arguments, [0xff, 0xff]);
        assert!(decode_operand(2, &[0x01, 0x02, 0x03]).is_err());
        assert!(decode_operand(9, &[0, 0, 0, 0]).is_err());
    }

    /// A registered fixture task keeps the VM suspended across frames, then
    /// writes its completion value into the result variable and resumes the
    /// script to `END`.
    #[test]
    fn fixture_task_waits_for_completion_and_writes_the_result_variable() {
        let body = script(&[
            Instr::new(124, 0, vec![2, 0, 0x71, 0x17, 0x2a]),
            Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&body).expect("fixture script decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_task_blocking(true);
        vm.begin("main", decoded);

        assert_eq!(
            vm.step(16).expect("task suspends"),
            StepOutcome::Task { id: 2 }
        );
        let pending = vm.pending_task().expect("task request is exposed").clone();
        assert_eq!(pending.id, 2);
        assert_eq!(pending.result_variable(), Some(0x1771));
        assert_eq!(pending.arguments, [0x2a]);
        let trace_len = vm.trace().len();

        // The VM stays on the TASK record until the host completes it.
        assert_eq!(
            vm.step(16).expect("still suspended"),
            StepOutcome::Task { id: 2 }
        );
        assert_eq!(vm.trace().len(), trace_len);

        let table = TaskTable::parse(b"task::Alpha\0task::Beta\0").expect("table parses");
        let mut registry = TaskRegistry::new(table);
        let started = Arc::new(AtomicUsize::new(0));
        assert_eq!(
            registry
                .register(
                    "Beta",
                    CountingTask {
                        remaining: 2,
                        value: 41,
                        started: Arc::clone(&started),
                    },
                )
                .expect("register Beta"),
            2
        );
        assert_eq!(registry.started(), 0);

        assert!(!registry.poll_vm(&mut vm).expect("first tick starts"));
        assert_eq!(registry.started(), 1);
        assert_eq!(registry.active(), Some(2));
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert_eq!(
            vm.step(16).expect("still waiting while the task runs"),
            StepOutcome::Task { id: 2 }
        );
        assert!(!registry.poll_vm(&mut vm).expect("second tick runs"));
        assert_eq!(
            vm.step(16).expect("still waiting after one tick"),
            StepOutcome::Task { id: 2 }
        );
        assert!(registry.poll_vm(&mut vm).expect("third tick completes"));
        assert_eq!(registry.active(), None);
        assert_eq!(registry.completed(), 1);
        assert_eq!(vm.state().int(0x1771), 41);
        assert_eq!(vm.step(16).expect("script ends"), StepOutcome::Ended);
        assert_eq!(vm.trace().len(), trace_len + 1);
    }

    /// An unknown task id is counted once and completed immediately, and the
    /// script continues to `END` without any handler or deadlock.
    #[test]
    fn task_without_handler_never_deadlocks_vm() {
        let body = script(&[
            Instr::new(124, 1, vec![0, 0, 99, 0, 0x72, 0x17]),
            Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&body).expect("fixture script decodes");
        let mut vm = Vm::with_seed(1);
        vm.set_task_blocking(true);
        vm.begin("main", decoded);
        assert_eq!(
            vm.step(16).expect("unknown task suspends"),
            StepOutcome::Task { id: 99 }
        );

        let table = TaskTable::parse(b"task::Alpha\0").expect("table parses");
        let mut registry = TaskRegistry::new(table);
        assert_eq!(
            registry
                .register("Alpha", |_request: &TaskRequest| TaskProgress::Done(1))
                .expect("register Alpha"),
            1
        );
        let mut continued = false;
        for _ in 0..8 {
            if registry.poll_vm(&mut vm).expect("unknown task completes") {
                continued = true;
                break;
            }
        }
        assert!(continued, "unknown task must complete immediately");
        assert_eq!(registry.unimplemented_total(), 1);
        assert_eq!(registry.unimplemented().get(&99), Some(&1));
        assert_eq!(registry.completed(), 1);
        assert_eq!(registry.active(), None);
        assert_eq!(vm.state().int(0x1772), 0);
        assert_eq!(vm.step(16).expect("script ends"), StepOutcome::Ended);
    }

    #[test]
    fn registry_rejects_names_outside_the_table_and_ids_outside_the_table() {
        let table = TaskTable::parse(b"task::Alpha\0").expect("table parses");
        let mut registry = TaskRegistry::new(table);
        assert!(registry.register("Missing", |_: &TaskRequest| TaskProgress::Running).is_err());
        assert!(registry.register_id(2, Box::new(|_: &TaskRequest| TaskProgress::Running)).is_err());
        assert!(registry.register_id(1, Box::new(|_: &TaskRequest| TaskProgress::Running)).is_ok());
        assert!(registry.has_handler(1));
        assert!(!registry.has_handler(2));
    }

    fn profile_with_tasks(names: &[&str]) -> EngineProfile {
        let mut rdata = Vec::new();
        for name in names {
            rdata.extend_from_slice(b"task::");
            rdata.extend_from_slice(name.as_bytes());
            rdata.push(0);
        }
        let image = crate::exe::ExeImage::parse(crate::fixtures::build_pe(
            &crate::fixtures::PePlan {
                pe32_plus: true,
                machine: 0x8664,
                image_base: 0x0000_0001_4000_0000,
                rdata,
                resources: Vec::new(),
            },
        ))
        .expect("synthetic executable parses");
        EngineProfile::from_exe(&image).expect("profile reads")
    }

    fn expr_field(text: &str) -> Vec<u8> {
        let length = i16::try_from(text.len()).expect("fixture expression is short");
        let mut out = (-length).to_le_bytes().to_vec();
        out.extend_from_slice(text.as_bytes());
        out.push(0);
        out
    }

    #[test]
    fn engine_tasks_register_from_profile_and_disposition_is_explicit() {
        let profile = profile_with_tasks(&[
            "BootLogo",
            "TitleMenu",
            "TitleShowAnime",
            "GameEvent",
        ]);
        let table = TaskTable::parse(
            b"task::BootLogo\0task::TitleMenu\0task::TitleShowAnime\0task::GameEvent\0",
        )
        .expect("table parses");
        let compat = TaskCompatConfig {
            entries: BTreeMap::from([(
                4,
                TaskCompatEntry {
                    result: -3,
                    ticks: 2,
                },
            )]),
        };
        let ticks = EngineTaskTicks::default()
            .with(EngineTask::BootLogo, 2)
            .with(EngineTask::TitleMenu, 0);
        let mut registry = TaskRegistry::with_compat(table.clone(), compat.clone());
        assert_eq!(registry.register_engine_tasks(Some(&profile), &ticks), 2);
        assert!(registry.has_handler(1));
        assert!(registry.has_handler(2));
        assert!(!registry.has_handler(3));
        assert!(!registry.has_handler(4));
        assert_eq!(
            disposition(1, &table, Some(&profile), &compat),
            TaskDisposition::Implemented(EngineTask::BootLogo)
        );
        assert_eq!(
            disposition(2, &table, Some(&profile), &compat),
            TaskDisposition::Implemented(EngineTask::TitleMenu)
        );
        assert_eq!(
            disposition(3, &table, Some(&profile), &compat),
            TaskDisposition::Unsupported
        );
        assert_eq!(
            disposition(4, &table, Some(&profile), &compat),
            TaskDisposition::Compat
        );
        assert_eq!(
            disposition(9, &table, Some(&profile), &compat),
            TaskDisposition::Unsupported
        );
    }

    #[test]
    fn fixture_concurrent_nested_tasks_and_vm_results_complete_bounded() {
        let profile = profile_with_tasks(&["BootLogo", "TitleMenu", "GameEvent"]);
        let table = TaskTable::parse(
            b"task::BootLogo\0task::TitleMenu\0task::GameEvent\0",
        )
        .expect("table parses");
        let compat = TaskCompatConfig {
            entries: BTreeMap::from([(
                3,
                TaskCompatEntry {
                    result: -5,
                    ticks: 1,
                },
            )]),
        };
        let ticks = EngineTaskTicks::default()
            .with(EngineTask::BootLogo, 2)
            .with(EngineTask::TitleMenu, 1);
        let mut registry = TaskRegistry::with_compat(table, compat.clone());
        assert_eq!(registry.register_engine_tasks(Some(&profile), &ticks), 2);

        let boot = TaskRequest::from_body(&[1, 0, 0x10, 0x00]);
        let title = TaskRequest::from_body(&[2, 0, 0x11, 0x00]);
        let game = TaskRequest::from_body(&[3, 0, 0x12, 0x00]);
        assert_eq!(registry.start(&boot), TaskUpdate::Running { id: 1 });
        assert_eq!(registry.start(&title), TaskUpdate::Running { id: 2 });
        assert_eq!(registry.start(&game), TaskUpdate::Running { id: 3 });
        assert_eq!(registry.active_tasks(), vec![1, 2, 3]);

        let mut finished = BTreeMap::new();
        for _ in 0..8 {
            for update in registry.tick_active() {
                if let TaskUpdate::Completed { id, result } = update {
                    finished.insert(id, result);
                }
            }
            if registry.active_tasks().is_empty() {
                break;
            }
        }
        assert_eq!(
            finished,
            BTreeMap::from([(1, 0), (2, 0), (3, -5)]),
            "concurrent and nested tasks complete with their results"
        );
        assert_eq!(registry.compat_total(), 1);
        assert_eq!(registry.unimplemented_total(), 0);
        assert!(registry.active_tasks().is_empty());

        let body = script(&[
            Instr::new(124, 0, vec![3, 0, 0x01, 0x12]),
            Instr::new(124, 0, vec![1, 0, 0x00, 0x12]),
            Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&body).expect("fixture script decodes");
        let mut state = crate::vm::state::State::with_seed(1);
        state.set_int(0x1201, 99);
        state.set_int(0x1200, 77);
        let mut vm = Vm::new(state);
        vm.set_task_blocking(true);
        vm.begin("main", decoded);
        let mut ended = false;
        for _ in 0..16 {
            match vm.step(16).expect("fixture step") {
                StepOutcome::Ended => {
                    ended = true;
                    break;
                }
                StepOutcome::Task { .. } => {
                    while !registry.poll_vm(&mut vm).expect("poll pending task") {}
                }
                other => panic!("unexpected outcome {other:?}"),
            }
        }
        assert!(ended, "the script reaches END within the bounded task loop");
        assert_eq!(vm.state().int(0x1201), -5);
        assert_eq!(vm.state().int(0x1200), 0);
        assert!(registry.active_tasks().is_empty());
    }

    #[test]
    fn unknown_or_unimplemented_task_is_reported_and_bounded() {
        let profile = profile_with_tasks(&["MessageWin", "GameEvent"]);
        let table = TaskTable::parse(b"task::MessageWin\0task::GameEvent\0")
            .expect("table parses");
        let compat = TaskCompatConfig {
            entries: BTreeMap::from([(
                2,
                TaskCompatEntry {
                    result: 17,
                    ticks: 0,
                },
            )]),
        };
        let ticks = EngineTaskTicks::default().with(EngineTask::MessageWin, 1);
        let mut registry = TaskRegistry::with_compat(table, compat);
        assert_eq!(registry.register_engine_tasks(Some(&profile), &ticks), 1);

        let body = script(&[
            Instr::new(124, 0, vec![99, 0, 0x00, 0x12]),
            Instr::new(124, 0, vec![2, 0, 0x01, 0x12]),
            Instr::new(124, 0, vec![1, 0, 0x02, 0x12]),
            Instr::new(25, 0, Vec::new()),
        ]);
        let decoded = script::decode(&body).expect("fixture script decodes");
        let mut state = crate::vm::state::State::with_seed(1);
        state.set_int(0x1200, 77);
        state.set_int(0x1201, 88);
        state.set_int(0x1202, 99);
        let mut vm = Vm::new(state);
        vm.set_task_blocking(true);
        vm.begin("main", decoded);
        let mut ended = false;
        for _ in 0..32 {
            match vm.step(16).expect("bounded step") {
                StepOutcome::Ended => {
                    ended = true;
                    break;
                }
                StepOutcome::Task { .. } => {
                    let mut polls = 0usize;
                    while !registry.poll_vm(&mut vm).expect("poll task") {
                        polls += 1;
                        assert!(polls < 8, "a task must not stay pending unboundedly");
                    }
                }
                other => panic!("unexpected outcome {other:?}"),
            }
        }
        assert!(ended, "unknown and unsupported tasks never deadlock the VM");
        assert_eq!(registry.unimplemented().get(&99), Some(&1));
        assert_eq!(registry.unimplemented_total(), 1);
        assert_eq!(registry.compat().get(&2), Some(&1));
        assert_eq!(registry.compat_total(), 1);
        assert_eq!(registry.started(), 3);
        assert_eq!(registry.completed(), 3);
        assert_eq!(vm.state().int(0x1200), 0);
        assert_eq!(vm.state().int(0x1201), 17);
        assert_eq!(vm.state().int(0x1202), 0);
    }

    #[test]
    fn task_flow_classifies_mainline_and_reports_usage() {
        let profile = profile_with_tasks(&["MessageWin", "GameEvent"]);
        let table = TaskTable::parse(b"task::MessageWin\0task::GameEvent\0")
            .expect("table parses");
        let script_profile = ScriptProfile::default();
        let mut farcall = 0u16.to_le_bytes().to_vec();
        farcall.extend(expr_field("10_scene"));
        farcall.extend_from_slice(&0u32.to_le_bytes());
        let root = script(&[
            Instr::new(22, 0, farcall),
            Instr::new(124, 0, vec![1, 0, 0x10, 0x00]),
            Instr::new(25, 0, Vec::new()),
        ]);
        let scene = script(&[
            Instr::new(124, 0, vec![2, 0, 0x11, 0x00, 0xaa]),
            Instr::new(124, 0, vec![2, 0]),
            Instr::new(25, 0, Vec::new()),
        ]);
        let compat = TaskCompatConfig::default();
        let build = || {
            let mut collector = TaskFlowCollector::new();
            collector.add_script(Some("00_flow"), &root, &script_profile);
            collector.add_script(Some("10_scene"), &scene, &script_profile);
            collector.finish(&table, Some(&profile), &compat)
        };
        let report = build();
        assert!(report.root_found);
        assert_eq!((report.scripts, report.mainline_scripts), (2, 2));
        assert_eq!((report.total_hits, report.mainline_hits), (3, 3));
        assert_eq!((report.implemented_ids, report.unsupported_ids), (1, 1));
        assert_eq!(report.unclassified, 0);
        assert_eq!((report.malformed, report.without_id), (0, 0));
        assert_eq!(report.entries.len(), 2);
        let message = &report.entries[0];
        assert_eq!(message.name.as_deref(), Some("MessageWin"));
        assert_eq!(message.disposition, TaskDisposition::Implemented(EngineTask::MessageWin));
        assert_eq!(message.usage.mainline_hits, 1);
        assert_eq!(
            message.usage.result_variables,
            BTreeMap::from([(Some(0x10), 1)])
        );
        let game = &report.entries[1];
        assert_eq!(game.name.as_deref(), Some("GameEvent"));
        assert_eq!(game.disposition, TaskDisposition::Unsupported);
        assert_eq!(game.usage.mainline_hits, 2);
        assert_eq!(
            game.usage.result_variables,
            BTreeMap::from([(None, 1), (Some(0x11), 1)])
        );
        assert_eq!(
            game.usage.argument_lengths,
            BTreeMap::from([(0, 1), (1, 1)])
        );
        let second = build();
        assert_eq!(report, second, "flow report is deterministic");
        assert_eq!(report.summary(), second.summary());
        assert_eq!(report.flow_hash(), second.flow_hash());

        let compat = TaskCompatConfig {
            entries: BTreeMap::from([(
                2,
                TaskCompatEntry {
                    result: 7,
                    ticks: 1,
                },
            )]),
        };
        let mut collector = TaskFlowCollector::new();
        collector.add_script(Some("00_flow"), &root, &script_profile);
        collector.add_script(Some("10_scene"), &scene, &script_profile);
        let compat_report = collector.finish(&table, Some(&profile), &compat);
        assert_eq!(compat_report.compat_ids, 1);
        assert_eq!(compat_report.unsupported_ids, 0);
        assert_eq!(compat_report.entries[1].disposition, TaskDisposition::Compat);
    }
}
