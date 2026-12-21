use std::collections::{BTreeMap, btree_map::Entry};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use thiserror::Error;

use crate::event::{EventEnvelope, RuntimeEvent};
use crate::id::{EventId, ThreadId, TurnId};

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum StoreError {
    #[error("event store I/O error: {0}")]
    Io(String),
    #[error("event serialization error: {0}")]
    Serialization(String),
    #[error("corrupt event at line {line}: {message}")]
    Corrupt { line: usize, message: String },
    #[error("event log already has an owner: {}", .0.display())]
    Locked(PathBuf),
    #[error("event store lock was poisoned")]
    Poisoned,
}

pub trait EventStore: Send + Sync {
    /// Append must not return success until the event is durable according to
    /// the store's contract.
    fn append(
        &self,
        thread_id: ThreadId,
        turn_id: Option<TurnId>,
        event: RuntimeEvent,
    ) -> Result<EventEnvelope, StoreError>;

    fn load_thread(&self, thread_id: &ThreadId) -> Result<Vec<EventEnvelope>, StoreError>;

    /// Read a turn and its position in the thread from one consistent snapshot.
    /// Return `None` if the thread has no `ThreadStarted` event.
    fn load_turn_snapshot(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
    ) -> Result<Option<TurnEventSnapshot>, StoreError> {
        Ok(TurnEventSnapshot::from_thread(
            &self.load_thread(thread_id)?,
            turn_id,
        ))
    }

    /// From one snapshot, return events with sequence strictly greater than
    /// the cursor, in the same order as `load_thread`.
    /// Return `None` if the full history lacks a `ThreadStarted` event.
    fn load_thread_after(
        &self,
        thread_id: &ThreadId,
        after_sequence: u64,
    ) -> Result<Option<Vec<EventEnvelope>>, StoreError> {
        let events = self.load_thread(thread_id)?;
        Ok(events.iter().any(is_thread_start).then(|| {
            events
                .into_iter()
                .filter(|event| event.sequence > after_sequence)
                .collect()
        }))
    }

    /// Share turn and recovery ownership across runtimes using this store.
    /// Custom stores may return a shared guard set or coordinate externally.
    fn thread_guards(&self) -> Option<&ThreadGuards> {
        None
    }
}

/// The requested turn's events and its relationship to the thread's latest boundary.
#[derive(Debug)]
pub struct TurnEventSnapshot {
    pub(crate) events: Vec<EventEnvelope>,
    pub(crate) latest_start: Option<usize>,
}

impl TurnEventSnapshot {
    /// Project the events of one thread in the same order as `EventStore::load_thread`.
    pub fn from_thread<'a>(
        events: impl IntoIterator<Item = &'a EventEnvelope>,
        turn_id: &TurnId,
    ) -> Option<Self> {
        let mut started = false;
        let mut turn = Self {
            events: Vec::new(),
            latest_start: None,
        };
        for event in events {
            started |= is_thread_start(event);
            if event.turn_id.as_ref() != Some(turn_id) {
                turn.latest_start = None;
                continue;
            }
            if matches!(event.event, RuntimeEvent::TurnStarted) {
                turn.latest_start = Some(turn.events.len());
            }
            turn.events.push(event.clone());
        }
        started.then_some(turn)
    }
}

/// In-process ownership shared by runtimes that use the same store instance.
#[derive(Debug, Default)]
pub struct ThreadGuards(Mutex<BTreeMap<ThreadId, Option<TurnId>>>);

impl ThreadGuards {
    pub(crate) fn try_acquire(
        &self,
        thread_id: &ThreadId,
    ) -> Result<Option<ActiveThread<'_>>, StoreError> {
        let mut active = self.0.lock().map_err(|_| StoreError::Poisoned)?;
        let Entry::Vacant(entry) = active.entry(thread_id.clone()) else {
            return Ok(None);
        };
        entry.insert(None);
        Ok(Some(ActiveThread {
            guards: self,
            thread_id: thread_id.clone(),
        }))
    }

    pub(crate) fn snapshot<T>(
        &self,
        thread_id: &ThreadId,
        read: impl FnOnce(Option<&TurnId>) -> T,
    ) -> Result<T, StoreError> {
        let active = self.0.lock().map_err(|_| StoreError::Poisoned)?;
        Ok(read(active.get(thread_id).and_then(Option::as_ref)))
    }
}

pub(crate) struct ActiveThread<'a> {
    guards: &'a ThreadGuards,
    thread_id: ThreadId,
}

impl ActiveThread<'_> {
    pub(crate) fn set_turn(&self, turn_id: TurnId) -> Result<(), StoreError> {
        let mut active = self.guards.0.lock().map_err(|_| StoreError::Poisoned)?;
        active.insert(self.thread_id.clone(), Some(turn_id));
        Ok(())
    }
}

impl Drop for ActiveThread<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.guards.0.lock() {
            active.remove(&self.thread_id);
        }
    }
}

#[derive(Debug, Default)]
struct MemoryState {
    next_sequence: u64,
    events: Vec<EventEnvelope>,
}

#[derive(Debug, Default)]
pub struct MemoryEventStore {
    guards: ThreadGuards,
    state: Mutex<MemoryState>,
}

impl MemoryEventStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn all_events(&self) -> Result<Vec<EventEnvelope>, StoreError> {
        self.state
            .lock()
            .map(|state| state.events.clone())
            .map_err(|_| StoreError::Poisoned)
    }
}

impl EventStore for MemoryEventStore {
    fn thread_guards(&self) -> Option<&ThreadGuards> {
        Some(&self.guards)
    }

    fn append(
        &self,
        thread_id: ThreadId,
        turn_id: Option<TurnId>,
        event: RuntimeEvent,
    ) -> Result<EventEnvelope, StoreError> {
        let mut state = self.state.lock().map_err(|_| StoreError::Poisoned)?;
        let envelope = make_envelope(state.next_sequence, thread_id, turn_id, event);
        state.next_sequence += 1;
        state.events.push(envelope.clone());
        Ok(envelope)
    }

    fn load_thread(&self, thread_id: &ThreadId) -> Result<Vec<EventEnvelope>, StoreError> {
        let state = self.state.lock().map_err(|_| StoreError::Poisoned)?;
        Ok(state
            .events
            .iter()
            .filter(|event| &event.thread_id == thread_id)
            .cloned()
            .collect())
    }

    fn load_thread_after(
        &self,
        thread_id: &ThreadId,
        after_sequence: u64,
    ) -> Result<Option<Vec<EventEnvelope>>, StoreError> {
        let state = self.state.lock().map_err(|_| StoreError::Poisoned)?;
        Ok(load_sorted_thread_after(
            &state.events,
            thread_id,
            after_sequence,
        ))
    }

    fn load_turn_snapshot(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
    ) -> Result<Option<TurnEventSnapshot>, StoreError> {
        let state = self.state.lock().map_err(|_| StoreError::Poisoned)?;
        Ok(project_turn(&state.events, thread_id, turn_id))
    }
}

#[derive(Debug)]
struct JsonlState {
    log: JsonlFile,
    next_sequence: u64,
    events: Vec<EventEnvelope>,
    write_failed: bool,
}

#[derive(Debug)]
struct JsonlFile {
    file: File,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for JsonlFile {
    fn drop(&mut self) {
        // A concurrent spawn may briefly inherit the descriptor before exec.
        // Release ownership explicitly instead of waiting for its last close.
        let _ = flock(&self.file, libc::LOCK_UN);
    }
}

/// Append-only JSONL store. Each successful append is flushed and `sync_data`'d
/// before observers or the next model iteration can see it.
#[derive(Debug)]
pub struct JsonlEventStore {
    guards: ThreadGuards,
    path: PathBuf,
    recovered_tail: Option<PathBuf>,
    state: Mutex<JsonlState>,
}

impl JsonlEventStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .map_err(io_error)?;
        let mut log = lock_log(file, &path)?;
        let file = &mut log.file;
        let mut events = Vec::new();
        let JournalTail {
            valid_bytes,
            torn_tail,
            needs_newline,
        } = scan_journal(file, |_, event| events.push(event))?;
        events.sort_by_key(|event| event.sequence);

        // Only an unterminated, syntactically incomplete final record is
        // repairable. Preserve it durably before modifying the original log.
        let recovered_tail = if let Some(bytes) = torn_tail {
            let mut backup_name = path.as_os_str().to_os_string();
            backup_name.push(format!(".torn-{}", EventId::new()));
            let backup_path = PathBuf::from(backup_name);
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut backup = options.open(&backup_path).map_err(io_error)?;
            backup.write_all(&bytes).map_err(io_error)?;
            backup.sync_all().map_err(io_error)?;
            #[cfg(unix)]
            File::open(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )
            .and_then(|directory| directory.sync_all())
            .map_err(io_error)?;
            file.set_len(valid_bytes).map_err(io_error)?;
            file.sync_all().map_err(io_error)?;
            Some(backup_path)
        } else {
            // A complete JSON value whose final newline was lost is retained.
            if needs_newline {
                file.write_all(b"\n").map_err(io_error)?;
                file.sync_data().map_err(io_error)?;
            }
            None
        };
        let next_sequence = events
            .iter()
            .map(|event| event.sequence)
            .max()
            .map_or(0, |sequence| sequence + 1);

        Ok(Self {
            guards: ThreadGuards::default(),
            path,
            recovered_tail,
            state: Mutex::new(JsonlState {
                log,
                next_sequence,
                events,
                write_failed: false,
            }),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Raw incomplete tail archived during this open, if any.
    #[must_use]
    pub fn recovered_tail_path(&self) -> Option<&Path> {
        self.recovered_tail.as_deref()
    }
}

impl EventStore for JsonlEventStore {
    fn thread_guards(&self) -> Option<&ThreadGuards> {
        Some(&self.guards)
    }

    fn append(
        &self,
        thread_id: ThreadId,
        turn_id: Option<TurnId>,
        event: RuntimeEvent,
    ) -> Result<EventEnvelope, StoreError> {
        let mut state = self.state.lock().map_err(|_| StoreError::Poisoned)?;
        if state.write_failed {
            return Err(StoreError::Io(
                "a previous append failed; reopen the event store before writing".to_owned(),
            ));
        }
        let envelope = make_envelope(state.next_sequence, thread_id, turn_id, event);
        let encoded = serde_json::to_vec(&envelope)
            .map_err(|error| StoreError::Serialization(error.to_string()))?;
        // Any I/O failure may leave a partial record. Do not append behind it.
        state.write_failed = true;
        let file = &mut state.log.file;
        file.write_all(&encoded).map_err(io_error)?;
        file.write_all(b"\n").map_err(io_error)?;
        file.flush().map_err(io_error)?;
        file.sync_data().map_err(io_error)?;
        state.write_failed = false;
        state.next_sequence += 1;
        state.events.push(envelope.clone());
        Ok(envelope)
    }

    fn load_thread(&self, thread_id: &ThreadId) -> Result<Vec<EventEnvelope>, StoreError> {
        let state = self.state.lock().map_err(|_| StoreError::Poisoned)?;
        Ok(state
            .events
            .iter()
            .filter(|event| &event.thread_id == thread_id)
            .cloned()
            .collect())
    }

    fn load_thread_after(
        &self,
        thread_id: &ThreadId,
        after_sequence: u64,
    ) -> Result<Option<Vec<EventEnvelope>>, StoreError> {
        let state = self.state.lock().map_err(|_| StoreError::Poisoned)?;
        Ok(load_sorted_thread_after(
            &state.events,
            thread_id,
            after_sequence,
        ))
    }

    fn load_turn_snapshot(
        &self,
        thread_id: &ThreadId,
        turn_id: &TurnId,
    ) -> Result<Option<TurnEventSnapshot>, StoreError> {
        let state = self.state.lock().map_err(|_| StoreError::Poisoned)?;
        Ok(project_turn(&state.events, thread_id, turn_id))
    }
}

fn project_turn(
    events: &[EventEnvelope],
    thread_id: &ThreadId,
    turn_id: &TurnId,
) -> Option<TurnEventSnapshot> {
    TurnEventSnapshot::from_thread(
        events.iter().filter(|event| &event.thread_id == thread_id),
        turn_id,
    )
}

fn load_sorted_thread_after(
    events: &[EventEnvelope],
    thread_id: &ThreadId,
    after_sequence: u64,
) -> Option<Vec<EventEnvelope>> {
    let start = events.partition_point(|event| event.sequence <= after_sequence);
    events
        .iter()
        .any(|event| &event.thread_id == thread_id && is_thread_start(event))
        .then(|| {
            events[start..]
                .iter()
                .filter(|event| &event.thread_id == thread_id)
                .cloned()
                .collect()
        })
}

pub(crate) fn is_thread_start(event: &EventEnvelope) -> bool {
    matches!(event.event, RuntimeEvent::ThreadStarted)
}

/// Project a turn from an existing log under the same ownership lock as a writer.
pub(crate) fn read_jsonl_turn(
    path: &Path,
    thread_id: &ThreadId,
    turn_id: &TurnId,
) -> Result<Option<TurnEventSnapshot>, StoreError> {
    let log = lock_log(File::open(path).map_err(io_error)?, path)?;
    let mut thread_started = false;
    let mut turn_events = Vec::new();
    let mut latest_other = None;
    scan_journal(&log.file, |line, event| {
        if &event.thread_id != thread_id {
            return;
        }
        thread_started |= is_thread_start(&event);
        // Replay sorts stably by sequence. The line breaks ties on old logs.
        let position = (event.sequence, line);
        if event.turn_id.as_ref() == Some(turn_id) {
            turn_events.push((position, event));
        } else {
            latest_other = latest_other.max(Some(position));
        }
    })?;
    if !thread_started {
        return Ok(None);
    }
    turn_events.sort_unstable_by_key(|(position, _)| *position);
    // A turn start is eligible only if the rest of the thread belongs to it.
    let latest_start = turn_events.iter().rposition(|(position, event)| {
        matches!(event.event, RuntimeEvent::TurnStarted)
            && latest_other.is_none_or(|other| *position > other)
    });
    Ok(Some(TurnEventSnapshot {
        events: turn_events.into_iter().map(|(_, event)| event).collect(),
        latest_start,
    }))
}

fn lock_log(file: File, _path: &Path) -> Result<JsonlFile, StoreError> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    flock(&file, libc::LOCK_EX | libc::LOCK_NB).map_err(|error| {
        if error.kind() == std::io::ErrorKind::WouldBlock {
            StoreError::Locked(_path.to_path_buf())
        } else {
            io_error(error)
        }
    })?;
    Ok(JsonlFile { file })
}

struct JournalTail {
    valid_bytes: u64,
    torn_tail: Option<Vec<u8>>,
    needs_newline: bool,
}

fn scan_journal(
    file: &File,
    mut visit: impl FnMut(usize, EventEnvelope),
) -> Result<JournalTail, StoreError> {
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut line_number = 0;
    let mut valid_bytes = 0_u64;
    let mut torn_tail = None;
    let mut needs_newline = false;
    loop {
        line.clear();
        let count = reader.read_until(b'\n', &mut line).map_err(io_error)?;
        if count == 0 {
            break;
        }
        line_number += 1;
        let terminated = line.ends_with(b"\n");
        if !line.iter().all(u8::is_ascii_whitespace) {
            match serde_json::from_slice::<EventEnvelope>(&line) {
                Ok(event) => visit(line_number, event),
                Err(error) if !terminated && error.is_eof() => {
                    torn_tail = Some(line);
                    break;
                }
                Err(error) => {
                    return Err(StoreError::Corrupt {
                        line: line_number,
                        message: error.to_string(),
                    });
                }
            }
        }
        valid_bytes += count as u64;
        needs_newline = !terminated;
    }
    Ok(JournalTail {
        valid_bytes,
        torn_tail,
        needs_newline,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn flock(file: &File, operation: libc::c_int) -> std::io::Result<()> {
    use std::io::ErrorKind;
    use std::os::fd::AsRawFd;

    loop {
        // SAFETY: the live file owns the descriptor for the duration of flock.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn make_envelope(
    sequence: u64,
    thread_id: ThreadId,
    turn_id: Option<TurnId>,
    event: RuntimeEvent,
) -> EventEnvelope {
    let at_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    EventEnvelope {
        id: EventId::new(),
        sequence,
        at_unix_ms,
        thread_id,
        turn_id,
        event,
    }
}

fn io_error(error: std::io::Error) -> StoreError {
    StoreError::Io(error.to_string())
}
