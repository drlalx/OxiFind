use std::{
    fmt, io,
    ops::ControlFlow,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[cfg(windows)]
use crate::ntfs::{NtfsMftSource, NtfsMultiVolumeSource, local_fixed_volumes};
use crate::{
    crawler::DirectorySource,
    persistence::AppSettings,
    search::{IndexSource, JournalCheckpoint, SearchIndex, SearchResult, UpdateBatch},
};

pub const RESULT_LIMIT: usize = 1_000;
pub const UPDATE_POLL_INTERVAL: Duration = Duration::from_secs(3);
pub const SNAPSHOT_QUIET_DELAY: Duration = Duration::from_secs(15);
pub const SNAPSHOT_MIN_SAVE_INTERVAL: Duration = Duration::from_secs(60);
pub const SNAPSHOT_MAX_DIRTY_AGE: Duration = Duration::from_secs(300);

/// Throttles snapshot serialization so bursts of filesystem events do not trigger 1s disk rewrites.
#[derive(Clone, Copy, Debug)]
pub struct SnapshotSavePolicy {
    dirty_since: Option<Instant>,
    last_change: Option<Instant>,
    last_saved: Instant,
}

impl SnapshotSavePolicy {
    pub fn new(now: Instant) -> Self {
        Self {
            dirty_since: None,
            last_change: None,
            last_saved: now,
        }
    }

    pub fn mark_dirty(&mut self, now: Instant) {
        if self.dirty_since.is_none() {
            self.dirty_since = Some(now);
        }
        self.last_change = Some(now);
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty_since.is_some()
    }

    pub fn should_save(&self, now: Instant) -> bool {
        let (Some(first_dirty), Some(last_change)) = (self.dirty_since, self.last_change) else {
            return false;
        };
        if now.saturating_duration_since(first_dirty) >= SNAPSHOT_MAX_DIRTY_AGE {
            return true;
        }
        now.saturating_duration_since(last_change) >= SNAPSHOT_QUIET_DELAY
            && now.saturating_duration_since(self.last_saved) >= SNAPSHOT_MIN_SAVE_INTERVAL
    }

    pub fn mark_saved(&mut self, now: Instant) {
        self.dirty_since = None;
        self.last_change = None;
        self.last_saved = now;
    }
}

/// Loads persisted settings, falling back to defaults on read or parse errors.
pub fn load_runtime_settings() -> AppSettings {
    let path = crate::persistence::default_settings_path();
    match crate::persistence::load_settings(&path) {
        Ok(settings) => settings,
        Err(err) => {
            eprintln!(
                "Warning: Failed to load settings from {}: {err}",
                path.display()
            );
            AppSettings::default()
        }
    }
}

/// Constructs a `DirectorySource` from the requested scope and persisted settings.
pub fn build_directory_source(scope: &IndexScope, settings: &AppSettings) -> DirectorySource {
    let source = match scope {
        IndexScope::LocalDrives if !settings.indexed_paths.is_empty() => {
            DirectorySource::with_roots(settings.indexed_paths.clone())
        }
        IndexScope::LocalDrives => DirectorySource::local_drives(),
        IndexScope::Root(root) => DirectorySource::new(root.clone()),
    };
    source.with_excluded_patterns(&settings.excluded_patterns)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SortColumn {
    #[default]
    Relevance,
    Name,
    Path,
    Type,
    Size,
    DateModified,
}

impl SortColumn {
    pub const ALL: [Self; 6] = [
        Self::Relevance,
        Self::Name,
        Self::Path,
        Self::Type,
        Self::Size,
        Self::DateModified,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Relevance => "Relevance",
            Self::Name => "Name",
            Self::Path => "Path",
            Self::Type => "Type",
            Self::Size => "Size",
            Self::DateModified => "Date Modified",
        }
    }

    pub fn query_key(self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::Name => "name",
            Self::Path => "path",
            Self::Type => "type",
            Self::Size => "size",
            Self::DateModified => "dm",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ResultSort {
    pub column: SortColumn,
    pub descending: bool,
}

impl ResultSort {
    /// Clicking the active column reverses it; any other column starts ascending.
    pub fn toggled(self, column: SortColumn) -> Self {
        Self {
            column,
            descending: self.column == column && !self.descending,
        }
    }

    pub fn header_label(self, column: SortColumn) -> String {
        match (self.column == column, self.descending) {
            (true, false) => format!("{} \u{2B06}", column.label()),
            (true, true) => format!("{} \u{2B07}", column.label()),
            (false, _) => column.label().to_owned(),
        }
    }

    pub fn label(self) -> String {
        let direction = if self.descending {
            "descending"
        } else {
            "ascending"
        };
        format!("Sort: {} ({direction})", self.column.label())
    }

    pub fn status_label(self) -> String {
        self.label()
    }
}

/// Prefixes the UI sort order, so a `sort:` term typed into the query still wins.
pub fn effective_query(query: &str, sort: ResultSort) -> String {
    if sort == ResultSort::default() {
        return query.to_owned();
    }
    let direction = if sort.descending { "-" } else { "" };
    format!("sort:{direction}{} {query}", sort.column.query_key())
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SearchRequest {
    pub revision: u64,
    pub query: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SearchResponse {
    pub revision: u64,
    pub results: Vec<SearchResult>,
}

#[derive(Debug)]
pub enum WorkerCommand {
    Search(SearchRequest),
    ApplyUpdates(UpdateBatch),
    UpdateFailed(String),
}

#[derive(Clone, Debug)]
pub enum WorkerResponse {
    IndexReady {
        indexed_items: usize,
        indexing_issues: usize,
        indexing_duration: Duration,
        initial_results: Vec<SearchResult>,
    },
    SearchResults(SearchResponse),
    IndexingFailed(String),
    /// Published after a batch was applied, with the latest query re-run against the new snapshot.
    IndexUpdated {
        indexed_items: usize,
        indexing_issues: usize,
        refreshed: SearchResponse,
    },
    UpdateFailed(String),
}

/// What the application indexes.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum IndexScope {
    /// Every local fixed drive, read from its master file table or root directories.
    #[default]
    LocalDrives,
    /// One directory, or one drive when the path is a drive root.
    Root(PathBuf),
}

impl fmt::Display for IndexScope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(windows)]
            Self::LocalDrives => formatter.write_str("all local drives"),
            #[cfg(not(windows))]
            Self::LocalDrives => formatter.write_str("all local filesystems"),
            Self::Root(root) => write!(formatter, "{}", root.display()),
        }
    }
}

pub trait WorkerNotifier: Send + 'static {
    fn notify(&self, response: WorkerResponse) -> Result<(), mpsc::SendError<WorkerResponse>>;
}

impl WorkerNotifier for mpsc::Sender<WorkerResponse> {
    fn notify(&self, response: WorkerResponse) -> Result<(), mpsc::SendError<WorkerResponse>> {
        self.send(response)
    }
}

pub fn spawn_search_worker<N: WorkerNotifier>(
    scope: IndexScope,
    command_tx: mpsc::Sender<WorkerCommand>,
    command_rx: mpsc::Receiver<WorkerCommand>,
    notifier: N,
) {
    let snapshot_path = match &scope {
        IndexScope::LocalDrives => Some(crate::persistence::default_snapshot_path()),
        _ => None,
    };
    spawn_search_worker_with_snapshot(scope, command_tx, command_rx, notifier, snapshot_path);
}

pub fn spawn_search_worker_with_snapshot<N: WorkerNotifier>(
    scope: IndexScope,
    command_tx: mpsc::Sender<WorkerCommand>,
    command_rx: mpsc::Receiver<WorkerCommand>,
    notifier: N,
    snapshot_path: Option<PathBuf>,
) {
    let settings = load_runtime_settings();
    let result_limit = settings.max_results.max(1);
    thread::spawn(move || match scope {
        #[cfg(windows)]
        IndexScope::LocalDrives => run_search_worker(
            NtfsMultiVolumeSource::new(local_fixed_volumes()),
            command_tx,
            command_rx,
            notifier,
            snapshot_path,
            result_limit,
        ),
        #[cfg(not(windows))]
        IndexScope::LocalDrives => run_search_worker(
            build_directory_source(&IndexScope::LocalDrives, &settings),
            command_tx,
            command_rx,
            notifier,
            snapshot_path,
            result_limit,
        ),
        #[cfg(windows)]
        IndexScope::Root(root) if is_volume_root(&root) => run_search_worker(
            NtfsMftSource::new(root),
            command_tx,
            command_rx,
            notifier,
            snapshot_path,
            result_limit,
        ),
        IndexScope::Root(root) => run_search_worker(
            build_directory_source(&IndexScope::Root(root), &settings),
            command_tx,
            command_rx,
            notifier,
            snapshot_path,
            result_limit,
        ),
    });
}

fn run_search_worker<S: IndexSource + Send + 'static, N: WorkerNotifier>(
    source: S,
    command_tx: mpsc::Sender<WorkerCommand>,
    command_rx: mpsc::Receiver<WorkerCommand>,
    notifier: N,
    snapshot_path: Option<PathBuf>,
    result_limit: usize,
) {
    let indexing_started = Instant::now();
    let mut loaded_from_cache = false;

    let mut index = if let Some(ref path) = snapshot_path
        && source.can_resume_from_snapshot()
    {
        match crate::persistence::load_snapshot(path) {
            Ok(Some(persisted)) => {
                loaded_from_cache = true;
                SearchIndex::from_persisted(persisted.entries, persisted.checkpoints)
            }
            _ => match SearchIndex::from_source(&source) {
                Ok(index) => index,
                Err(error) => {
                    let _ = notifier.notify(WorkerResponse::IndexingFailed(error.to_string()));
                    return;
                }
            },
        }
    } else {
        match SearchIndex::from_source(&source) {
            Ok(index) => index,
            Err(error) => {
                let _ = notifier.notify(WorkerResponse::IndexingFailed(error.to_string()));
                return;
            }
        }
    };

    if let Some(ref path) = snapshot_path
        && !loaded_from_cache
    {
        let _ =
            crate::persistence::save_snapshot(path, index.journal_checkpoints(), index.entries());
    }

    if notifier
        .notify(WorkerResponse::IndexReady {
            indexed_items: index.len(),
            indexing_issues: index.indexing_issue_count(),
            indexing_duration: indexing_started.elapsed(),
            initial_results: index.search_results("", result_limit),
        })
        .is_err()
    {
        return;
    }

    spawn_update_poller(source, index.journal_checkpoints().to_vec(), command_tx);

    let mut latest = SearchRequest::default();
    let mut save_policy = SnapshotSavePolicy::new(Instant::now());
    while let Ok(first) = command_rx.recv() {
        let mut pending_search: Option<SearchRequest> = None;
        let mut pending_updates: Option<UpdateBatch> = None;
        let mut pending_failures: Vec<String> = Vec::new();

        let mut enqueue = |cmd: WorkerCommand| match cmd {
            WorkerCommand::Search(req) => pending_search = Some(req),
            WorkerCommand::ApplyUpdates(batch) => match pending_updates.as_mut() {
                Some(existing) => {
                    existing.updates.extend(batch.updates);
                    existing.issues.extend(batch.issues);
                    existing.checkpoints = batch.checkpoints;
                }
                None => pending_updates = Some(batch),
            },
            WorkerCommand::UpdateFailed(msg) => pending_failures.push(msg),
        };

        enqueue(first);
        while let Ok(next) = command_rx.try_recv() {
            enqueue(next);
        }

        // Always prioritize answering user search queries before applying background index updates.
        if let Some(request) = pending_search
            && notifier
                .notify(handle_command_with_limit(
                    &mut index,
                    &mut latest,
                    WorkerCommand::Search(request),
                    result_limit,
                ))
                .is_err()
        {
            return;
        }

        if let Some(batch) = pending_updates {
            if notifier
                .notify(handle_command_with_limit(
                    &mut index,
                    &mut latest,
                    WorkerCommand::ApplyUpdates(batch),
                    result_limit,
                ))
                .is_err()
            {
                return;
            }
            let now = Instant::now();
            save_policy.mark_dirty(now);
            if let Some(ref path) = snapshot_path
                && save_policy.should_save(now)
                && crate::persistence::save_snapshot(
                    path,
                    index.journal_checkpoints(),
                    index.entries(),
                )
                .is_ok()
            {
                save_policy.mark_saved(now);
            }
        }

        for msg in pending_failures {
            if notifier
                .notify(handle_command_with_limit(
                    &mut index,
                    &mut latest,
                    WorkerCommand::UpdateFailed(msg),
                    result_limit,
                ))
                .is_err()
            {
                return;
            }
        }
    }

    if let Some(ref path) = snapshot_path
        && save_policy.is_dirty()
    {
        let _ =
            crate::persistence::save_snapshot(path, index.journal_checkpoints(), index.entries());
    }
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn handle_command(
    index: &mut SearchIndex,
    latest: &mut SearchRequest,
    command: WorkerCommand,
) -> WorkerResponse {
    handle_command_with_limit(index, latest, command, RESULT_LIMIT)
}

pub(crate) fn handle_command_with_limit(
    index: &mut SearchIndex,
    latest: &mut SearchRequest,
    command: WorkerCommand,
    limit: usize,
) -> WorkerResponse {
    match command {
        WorkerCommand::Search(request) => {
            let response = SearchResponse {
                revision: request.revision,
                results: index.search_results(&request.query, limit),
            };
            *latest = request;
            WorkerResponse::SearchResults(response)
        }
        WorkerCommand::ApplyUpdates(batch) => {
            index.apply(batch);
            WorkerResponse::IndexUpdated {
                indexed_items: index.len(),
                indexing_issues: index.indexing_issue_count(),
                refreshed: SearchResponse {
                    revision: latest.revision,
                    results: index.search_results(&latest.query, limit),
                },
            }
        }
        WorkerCommand::UpdateFailed(message) => WorkerResponse::UpdateFailed(message),
    }
}

fn spawn_update_poller<S: IndexSource + Send + 'static>(
    source: S,
    mut checkpoints: Vec<JournalCheckpoint>,
    command_tx: mpsc::Sender<WorkerCommand>,
) {
    thread::spawn(move || {
        loop {
            match poll_updates(&source, &mut checkpoints) {
                ControlFlow::Break(()) => return,
                ControlFlow::Continue(Some(command)) => {
                    if command_tx.send(command).is_err() {
                        return;
                    }
                }
                ControlFlow::Continue(None) => {}
            }

            thread::sleep(UPDATE_POLL_INTERVAL);
        }
    });
}

pub(crate) fn poll_updates(
    source: &impl IndexSource,
    checkpoints: &mut Vec<JournalCheckpoint>,
) -> ControlFlow<(), Option<WorkerCommand>> {
    match UpdateBatch::collect(source, checkpoints) {
        Ok(batch) => {
            checkpoints.clone_from(&batch.checkpoints);
            ControlFlow::Continue((!batch.is_empty()).then_some(WorkerCommand::ApplyUpdates(batch)))
        }
        Err(error) if error.kind() == io::ErrorKind::Unsupported => ControlFlow::Break(()),
        Err(error) => ControlFlow::Continue(Some(WorkerCommand::UpdateFailed(format!(
            "Index update failed: {error}"
        )))),
    }
}

pub fn is_volume_root(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    match bytes {
        [drive, b':', b'\\'] | [drive, b':', b'/'] if drive.is_ascii_alphabetic() => true,
        [drive, b':'] if drive.is_ascii_alphabetic() => true,
        [b'/'] => true,
        _ => false,
    }
}

pub const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
pub const FILE_ATTRIBUTE_SYSTEM: u32 = 0x0000_0004;
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
pub const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x0000_0020;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

pub fn describe_attributes(attributes: u32) -> String {
    let kind = if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        "Folder"
    } else {
        "File"
    };
    [
        (FILE_ATTRIBUTE_READONLY, "read-only"),
        (FILE_ATTRIBUTE_HIDDEN, "hidden"),
        (FILE_ATTRIBUTE_SYSTEM, "system"),
    ]
    .into_iter()
    .filter(|(flag, _)| attributes & flag != 0)
    .fold(kind.to_owned(), |description, (_, label)| {
        format!("{description}, {label}")
    })
}

pub fn split_result_path(path_str: &str) -> (String, String) {
    let trimmed = path_str.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return (path_str.to_owned(), String::new());
    }
    if let Some(pos) = trimmed.rfind(['/', '\\']) {
        let name = trimmed[pos + 1..].to_owned();
        let mut folder = trimmed[..pos].to_owned();
        if folder.ends_with(':') {
            folder.push(path_str.chars().nth(pos).unwrap_or('\\'));
        } else if folder.is_empty() && (path_str.starts_with('/') || path_str.starts_with('\\')) {
            folder.push(path_str.chars().next().unwrap_or('/'));
        }
        (name, folder)
    } else {
        (path_str.to_owned(), String::new())
    }
}

/// Formats an optional byte size into a compact human-readable string (`B`..`TB`).
pub fn format_file_size(size: Option<u64>) -> String {
    let Some(size) = size else {
        return String::new();
    };
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = size as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    let unit_label = UNITS.get(unit).copied().unwrap_or("TB");
    if unit == 0 || value.fract() == 0.0 {
        format!("{value:.0} {unit_label}")
    } else {
        format!("{value:.1} {unit_label}")
    }
}

/// Formats an optional Unix timestamp in local time, falling back to UTC if unavailable.
pub fn format_modified_time(timestamp: Option<i64>) -> String {
    let Some(timestamp) = timestamp else {
        return String::new();
    };
    if let Some((year, month, day, hours, minutes, seconds)) = local_datetime_components(timestamp)
    {
        return format!("{year:04}-{month:02}-{day:02} {hours:02}:{minutes:02}:{seconds:02}");
    }
    format_modified_time_utc(Some(timestamp))
}

/// Formats an optional Unix timestamp deterministically in UTC (`YYYY-MM-DD HH:MM:SS`).
pub fn format_modified_time_utc(timestamp: Option<i64>) -> String {
    let Some(timestamp) = timestamp else {
        return String::new();
    };
    let days = timestamp.div_euclid(86_400);
    let seconds = timestamp.rem_euclid(86_400);
    let (year, month, day) = civil_date_from_days(days);
    let hours = seconds / 3_600;
    let minutes = (seconds % 3_600) / 60;
    let seconds = seconds % 60;
    format!("{year:04}-{month:02}-{day:02} {hours:02}:{minutes:02}:{seconds:02}")
}

fn civil_date_from_days(days_since_unix_epoch: i64) -> (i64, i64, i64) {
    let z = i128::from(days_since_unix_epoch) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year as i64, month as i64, day as i64)
}

#[cfg(unix)]
fn local_datetime_components(timestamp: i64) -> Option<(i64, u32, u32, u32, u32, u32)> {
    let time_t = libc::time_t::try_from(timestamp).ok()?;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: `time_t` and `tm` are valid stack allocations; `localtime_r` initializes `tm` on non-null return.
    let result = unsafe { libc::localtime_r(&time_t, tm.as_mut_ptr()) };
    if result.is_null() {
        return None;
    }
    // SAFETY: `localtime_r` returned non-null, so `tm` is fully initialized.
    let tm = unsafe { tm.assume_init() };
    Some((
        i64::from(tm.tm_year) + 1900,
        u32::try_from(tm.tm_mon + 1).ok()?,
        u32::try_from(tm.tm_mday).ok()?,
        u32::try_from(tm.tm_hour).ok()?,
        u32::try_from(tm.tm_min).ok()?,
        u32::try_from(tm.tm_sec).ok()?,
    ))
}

#[cfg(windows)]
fn local_datetime_components(timestamp: i64) -> Option<(i64, u32, u32, u32, u32, u32)> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

    // Seconds between Windows FILETIME epoch (1601-01-01) and Unix epoch (1970-01-01).
    const UNIX_TO_FILETIME_SECS: i128 = 11_644_473_600;
    let ticks = u64::try_from(
        i128::from(timestamp)
            .checked_add(UNIX_TO_FILETIME_SECS)?
            .checked_mul(10_000_000)?,
    )
    .ok()?;
    let filetime = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc_system_time = SYSTEMTIME::default();
    let mut local_system_time = SYSTEMTIME::default();
    // SAFETY: Valid pointers to stack-allocated `FILETIME` and `SYSTEMTIME` structs.
    unsafe {
        FileTimeToSystemTime(&filetime, &mut utc_system_time).ok()?;
        SystemTimeToTzSpecificLocalTime(None, &utc_system_time, &mut local_system_time).ok()?;
    }
    Some((
        i64::from(local_system_time.wYear),
        u32::from(local_system_time.wMonth),
        u32::from(local_system_time.wDay),
        u32::from(local_system_time.wHour),
        u32::from(local_system_time.wMinute),
        u32::from(local_system_time.wSecond),
    ))
}

#[cfg(not(any(unix, windows)))]
fn local_datetime_components(_timestamp: i64) -> Option<(i64, u32, u32, u32, u32, u32)> {
    None
}

pub fn run_service(
    scope: IndexScope,
    delay_seconds: u32,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    println!("==> OxiFind Background Service initializing...");

    if delay_seconds > 0 {
        println!(
            "==> Startup delay: waiting {delay_seconds} seconds before indexing / monitoring..."
        );
        thread::sleep(Duration::from_secs(delay_seconds as u64));
    }

    let settings = load_runtime_settings();

    // One source instance is used for the initial load, the watcher and polling: the watcher
    // state lives in the instance, so a second instance would never report any change.
    #[cfg(windows)]
    let source: Box<dyn IndexSource> = match &scope {
        IndexScope::LocalDrives => Box::new(NtfsMultiVolumeSource::new(local_fixed_volumes())),
        IndexScope::Root(root) if is_volume_root(root) => {
            Box::new(NtfsMftSource::new(root.clone()))
        }
        IndexScope::Root(_) => Box::new(build_directory_source(&scope, &settings)),
    };
    #[cfg(not(windows))]
    let source: Box<dyn IndexSource> = {
        let dir_source = build_directory_source(&scope, &settings);
        let root_list: Vec<String> = dir_source
            .roots()
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        println!("==> Configured roots: {}", root_list.join(", "));
        Box::new(dir_source)
    };

    let snapshot_path = crate::persistence::default_snapshot_path();

    println!(
        "==> Checking for existing database snapshot at {}...",
        snapshot_path.display()
    );
    let mut index = match crate::persistence::load_snapshot(&snapshot_path) {
        Ok(Some(persisted)) if source.can_resume_from_snapshot() => {
            println!(
                "==> Reusing existing database with {} items (timestamp: {}).",
                persisted.entries.len(),
                persisted.timestamp_secs
            );
            for issue in source.start_watching() {
                eprintln!("Warning: {}: {}", issue.path.display(), issue.message);
            }
            SearchIndex::from_persisted(persisted.entries, persisted.checkpoints)
        }
        other => {
            if let Ok(Some(persisted)) = &other {
                println!(
                    "==> Existing snapshot with {} items cannot be reconciled for this source; rebuilding.",
                    persisted.entries.len()
                );
            }
            println!("==> Starting full filesystem crawl for scope '{scope}'...");

            let idx = SearchIndex::from_source(&source)?;
            println!(
                "==> Full scan complete: indexed {} items ({} issue(s)).",
                idx.len(),
                idx.indexing_issue_count()
            );
            crate::persistence::save_snapshot(
                &snapshot_path,
                idx.journal_checkpoints(),
                idx.entries(),
            )?;
            idx
        }
    };

    println!("==> Background service active: monitoring filesystem for changes...");

    let mut checkpoints = index.journal_checkpoints().to_vec();
    let mut save_policy = SnapshotSavePolicy::new(Instant::now());

    loop {
        thread::sleep(UPDATE_POLL_INTERVAL);
        match poll_updates(&source, &mut checkpoints) {
            ControlFlow::Break(()) => {
                if save_policy.is_dirty() {
                    let _ = crate::persistence::save_snapshot(
                        &snapshot_path,
                        index.journal_checkpoints(),
                        index.entries(),
                    );
                }
                println!("==> Source update polling completed.");
                break;
            }
            ControlFlow::Continue(Some(WorkerCommand::ApplyUpdates(batch))) => {
                let batch_size = batch.updates.len();
                index.apply(batch);
                if batch_size > 0 {
                    save_policy.mark_dirty(Instant::now());
                    println!(
                        "==> Applied {batch_size} change(s). In-memory index: {} items.",
                        index.len()
                    );
                }
            }
            ControlFlow::Continue(Some(WorkerCommand::UpdateFailed(msg))) => {
                eprintln!("Warning: {msg}");
            }
            ControlFlow::Continue(None) => {}
            ControlFlow::Continue(Some(WorkerCommand::Search(_))) => {}
        }

        let now = Instant::now();
        if save_policy.should_save(now) {
            match crate::persistence::save_snapshot(
                &snapshot_path,
                index.journal_checkpoints(),
                index.entries(),
            ) {
                Ok(()) => {
                    save_policy.mark_saved(now);
                    println!("==> Persisted database snapshot ({} items).", index.len());
                }
                Err(e) => {
                    eprintln!("Warning: Failed to save updated snapshot: {e}");
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::SearchEntry;
    use std::sync::mpsc;

    #[test]
    fn honors_result_limit_above_200_and_caps_at_limit() {
        let entries = (0..250)
            .map(|index| {
                let path = PathBuf::from(format!(r"C:\fixture\result-{index:03}.toml"));
                SearchEntry::from_path(path.display().to_string(), path)
            })
            .collect();
        let mut index = SearchIndex::from_persisted(entries, Vec::new());

        let default_response = handle_command(
            &mut index,
            &mut SearchRequest::default(),
            WorkerCommand::Search(SearchRequest {
                revision: 1,
                query: "result-".to_owned(),
            }),
        );
        let WorkerResponse::SearchResults(default_response) = default_response else {
            panic!("a search must be answered with search results");
        };
        assert_eq!(default_response.results.len(), 250);

        let capped_response = handle_command_with_limit(
            &mut index,
            &mut SearchRequest::default(),
            WorkerCommand::Search(SearchRequest {
                revision: 2,
                query: "result-".to_owned(),
            }),
            50,
        );
        let WorkerResponse::SearchResults(capped_response) = capped_response else {
            panic!("a search must be answered with search results");
        };
        assert_eq!(capped_response.results.len(), 50);
    }

    #[test]
    fn formats_sizes_and_utc_timestamps() {
        assert_eq!(format_file_size(Some(0)), "0 B");
        assert_eq!(format_file_size(Some(1536)), "1.5 KB");
        assert_eq!(format_file_size(Some(2 * 1024 * 1024)), "2 MB");
        assert_eq!(format_file_size(None), "");
        assert_eq!(format_modified_time_utc(Some(0)), "1970-01-01 00:00:00");
        assert_eq!(format_modified_time_utc(None), "");
        assert_eq!(format_modified_time(None), "");
        assert_eq!(format_modified_time(Some(0)).len(), 19);
    }

    #[test]
    fn skips_stale_search_commands_in_worker() {
        let (command_tx, command_rx) = mpsc::channel();
        let (response_tx, response_rx) = mpsc::channel();

        let temp_dir =
            std::env::temp_dir().join(format!("oxifind-eng-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let file_path = temp_dir.join("testfile.txt");
        let _ = std::fs::write(&file_path, "hello");

        spawn_search_worker(
            IndexScope::Root(temp_dir.clone()),
            command_tx.clone(),
            command_rx,
            response_tx,
        );

        let mut ready = false;
        while let Ok(resp) = response_rx.recv() {
            if let WorkerResponse::IndexReady { .. } = resp {
                ready = true;
                break;
            }
        }
        assert!(ready);

        let _ = command_tx.send(WorkerCommand::Search(SearchRequest {
            revision: 1,
            query: "t".to_owned(),
        }));
        let _ = command_tx.send(WorkerCommand::Search(SearchRequest {
            revision: 2,
            query: "te".to_owned(),
        }));
        let _ = command_tx.send(WorkerCommand::Search(SearchRequest {
            revision: 3,
            query: "test".to_owned(),
        }));

        let mut last_rev = 0;
        while let Ok(resp) = response_rx.recv() {
            if let WorkerResponse::SearchResults(SearchResponse { revision, .. }) = resp {
                last_rev = revision;
                if revision == 3 {
                    break;
                }
            }
        }
        assert_eq!(last_rev, 3);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn formats_index_scope_display_appropriately_for_platform() {
        #[cfg(windows)]
        assert_eq!(format!("{}", IndexScope::LocalDrives), "all local drives");
        #[cfg(not(windows))]
        assert_eq!(
            format!("{}", IndexScope::LocalDrives),
            "all local filesystems"
        );

        assert_eq!(
            format!("{}", IndexScope::Root(PathBuf::from("/test/path"))),
            "/test/path"
        );
    }

    #[test]
    fn snapshot_save_policy_throttles_bursts_and_flushes_after_quiet_or_max_age() {
        let start = Instant::now();
        let mut policy = SnapshotSavePolicy::new(start);
        assert!(!policy.is_dirty());
        assert!(!policy.should_save(start + Duration::from_secs(600)));

        // Continuous burst updates within quiet window & min save interval stay deferred.
        policy.mark_dirty(start + Duration::from_secs(1));
        assert!(policy.is_dirty());
        assert!(!policy.should_save(start + Duration::from_secs(5)));
        assert!(!policy.should_save(start + Duration::from_secs(20))); // < min save interval (60s)

        // After quiet delay AND min save interval, save is allowed.
        assert!(policy.should_save(start + Duration::from_secs(65)));
        policy.mark_saved(start + Duration::from_secs(65));
        assert!(!policy.is_dirty());

        // Continuous updates with no quiet gap still flush once max dirty age (300s) is reached.
        let t1 = start + Duration::from_secs(70);
        policy.mark_dirty(t1);
        for step in (75..=365).step_by(10) {
            let now = start + Duration::from_secs(step);
            policy.mark_dirty(now);
            assert!(!policy.should_save(now), "saved too early at +{step}s");
        }
        assert!(policy.should_save(start + Duration::from_secs(370)));
    }

    #[test]
    fn build_directory_source_applies_settings_paths_and_exclusions() {
        let settings = crate::persistence::AppSettings {
            indexed_paths: vec![
                PathBuf::from("/tmp/oxifind-a"),
                PathBuf::from("/tmp/oxifind-b"),
            ],
            excluded_patterns: vec!["node_modules".to_owned(), "*/.cache/*".to_owned()],
            ..crate::persistence::AppSettings::default()
        };

        let local_source = build_directory_source(&IndexScope::LocalDrives, &settings);
        assert_eq!(
            local_source.roots(),
            &[
                PathBuf::from("/tmp/oxifind-a"),
                PathBuf::from("/tmp/oxifind-b")
            ]
        );
        assert!(
            local_source
                .excluded_names()
                .contains(&"node_modules".to_owned())
        );
        assert!(local_source.excluded_names().contains(&".cache".to_owned()));

        let root_source =
            build_directory_source(&IndexScope::Root(PathBuf::from("/tmp/explicit")), &settings);
        assert_eq!(root_source.roots(), &[PathBuf::from("/tmp/explicit")]);
        assert!(root_source.excluded_names().contains(&".cache".to_owned()));
    }
}
