//! The long-lived owner of one history database: it keeps the database open and suggestions in memory, and
//! answers smcli clients over a private Unix-domain socket. Started on demand by clients; exits when idle.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::context_cache::ContextCache;
use anyhow::Result;
use rusqlite::Connection;
use smcli_core::caller::{CallerContext, LaunchSettings};
use smcli_core::command_source::CommandSource;
use smcli_core::config::{CaptureFilter, SmcliConfig};
use smcli_core::entry::SearchEntry;
use smcli_core::history::{CapturedHistory, NewRun, Run, user_name};
use smcli_core::ranking::{RankingContext, Signal};
use smcli_core::request::{
    Embed as EmbedQuery, Ranked, Record as RecordQuery, Request, Search as SearchQuery,
    Select as SelectQuery,
};
use smcli_core::service_location::{ServiceLocation, build};
use smcli_core::service_protocol::{
    FailureCode, IO_TIMEOUT, MAX_CONNECTIONS, MAX_MESSAGE_BYTES, Operation, ServiceRequest,
    ServiceResponse, VERSION, decode_line, encode_line,
};
use smcli_core::suggestion_index::SuggestionIndex;
use smcli_core::time::now;
use smcli_core::unix_socket::{SocketConnection, SocketError, listen_unix};
use smcli_search::commands::CommandIndex;
use smcli_search::corpus::{CorpusState, SearchSignals};
use smcli_search::native::history_files;
use smcli_search::setup::index_directory;
use smcli_search::{HistorySearch, ModelId, Potion};

use crate::file_search::FileSearch;

/// Reused for the same directory, project and native files, for up to five minutes (frecency drifts with time).
struct SearchCorpus {
    /// Path, size and modification time of each native history file read.
    native: Vec<String>,
    built: Instant,
    state: CorpusState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStats([(u64, u64, u64, i64, i64, i64, i64); 3]);

impl FileStats {
    fn read(files: &[PathBuf; 3]) -> Result<Self> {
        let mut stats = [(0, 0, 0, 0, 0, 0, 0); 3];
        for (stamp, path) in stats.iter_mut().zip(files) {
            let m = std::fs::metadata(path)?;
            *stamp = (
                m.dev(),
                m.ino(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            );
        }
        Ok(Self(stats))
    }
}

/// All history state, behind one lock.
struct State {
    db: Connection,
    /// Built on the first suggest and dropped whenever another process changes the database.
    index: Option<SuggestionIndex>,
    data_version: i64,
    history_revision: u64,
    /// Bumped on every create, rebuild or in-place change of `corpus`; the engine skips its index sync when it is unchanged.
    corpus_generation: u64,
    last_activity: Instant,
    /// The corpus follows history writes; the engine follows model content only.
    engine: Option<(ModelId, Arc<HistorySearch>)>,
    corpus: Option<SearchCorpus>,
    model_lock: Option<std::fs::File>,
}

pub struct Service {
    history: CapturedHistory,
    location: ServiceLocation,
    idle: Duration,
    user: String,
    /// Stamped on every response so clients can tell this service is from an older build.
    build: Option<String>,
    launch: LaunchSettings,
    state: Mutex<State>,
    model_ids: Mutex<HashMap<PathBuf, (FileStats, ModelId)>>,
    /// Searches run one at a time, outside `state`, so records aren't held up by one.
    searching: Mutex<()>,
    active: AtomicUsize,
    /// Directory context from cache: discovery is a few stats, and Git status refreshes in the background.
    contexts: ContextCache,
    file_search: FileSearch,
    /// Command-completion sync: the index, programs known after the last sync, programs looked up per PATH, and a one-at-a-time flag.
    command_sync: Mutex<CommandSync>,
}

/// State for the service-owned `@@` index sync (design: "Sync, not per-program add").
/// `known` includes indexed, example-less and history programs from the last sync; a record
/// re-triggers for a program not yet looked up on this PATH, or an absent program now resolving on it.
struct CommandSync {
    index: Option<Arc<CommandIndex>>,
    known: HashSet<String>,
    absent: HashSet<String>,
    /// Per PATH snapshot, the programs already looked up there (capped at 16 PATHs).
    checked: HashMap<String, HashSet<String>>,
    running: bool,
}

fn data_version(db: &Connection) -> Result<i64> {
    Ok(db.query_row("PRAGMA data_version", [], |r| r.get(0))?)
}

fn inode(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.ino())
}

/// Program actually run, using the alias expansion when present.
fn recorded_program(command: &str, expanded: Option<&str>) -> Option<String> {
    let command = expanded.unwrap_or(command);
    smcli_core::parse::program_of(
        command,
        smcli_core::parse::CommandBreakdown::parse(command).as_ref(),
    )
}

impl Service {
    pub fn new(
        history: CapturedHistory,
        location: ServiceLocation,
        launch: LaunchSettings,
    ) -> Result<Arc<Self>> {
        let db = history.open_connection()?;
        let version = data_version(&db)?;
        let home = launch.home.clone();
        // The file search reaches back into `state` through a weak handle, set once the service exists.
        let service = Arc::new_cyclic(|weak: &std::sync::Weak<Service>| {
            let (scores_handle, record_handle) = (weak.clone(), weak.clone());
            let file_search = FileSearch::new(
                launch.fff_max,
                launch.fff_idle,
                Box::new(move |root| {
                    let Some(service) = scores_handle.upgrade() else {
                        return Default::default();
                    };
                    let state = service.lock();
                    let time = now();
                    let picks = service
                        .history
                        .scope_selection_scores(root, time, &state.db)
                        .unwrap_or_default();
                    let visits = service
                        .history
                        .directory_scores(root, time, &state.db)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|(path, score)| (path.trim_end_matches('/').to_owned(), score))
                        .collect();
                    (picks, visits)
                }),
                Box::new(move |root, path, mode, query, directory, cwd, config| {
                    let Some(service) = record_handle.upgrade() else {
                        return Ok(());
                    };
                    let filter = CaptureFilter::new(&(SmcliConfig::load(config)?))?;
                    if !filter.allows(query, directory)
                        || cwd.is_some_and(|cwd| !filter.allows(query, cwd))
                    {
                        return Ok(());
                    }
                    let mut state = service.lock();
                    state.last_activity = Instant::now();
                    service
                        .history
                        .record_selection(root, path, mode, query, cwd, now(), &state.db)
                }),
                home.clone(),
            )
            .refuse_roots_holding(
                std::fs::canonicalize(&history.path).unwrap_or_else(|_| history.path.clone()),
            );
            Service {
                build: std::env::current_exe().ok().and_then(|exe| build(&exe)),
                history,
                location,
                idle: launch.idle,
                user: user_name(),
                launch,
                state: Mutex::new(State {
                    db,
                    index: None,
                    data_version: version,
                    history_revision: 0,
                    corpus_generation: 0,
                    last_activity: Instant::now(),
                    engine: None,
                    corpus: None,
                    model_lock: None,
                }),
                model_ids: Mutex::new(HashMap::new()),
                searching: Mutex::new(()),
                active: AtomicUsize::new(0),
                contexts: ContextCache::new(),
                file_search,
                command_sync: Mutex::new(CommandSync {
                    index: None,
                    known: HashSet::new(),
                    absent: HashSet::new(),
                    checked: HashMap::new(),
                    running: false,
                }),
            }
        });
        Ok(service)
    }

    /// A poisoned lock only means a handler panicked mid-request; the state itself is still usable.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn touch(&self) {
        self.lock().last_activity = Instant::now();
    }

    fn claim_idle_shutdown(&self) -> bool {
        let state = self.lock();
        if state.last_activity.elapsed() <= self.idle {
            return false;
        }
        self.active
            .compare_exchange(0, MAX_CONNECTIONS, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn run(self: &Arc<Self>) -> Result<()> {
        let listener = listen_unix(&self.location.socket)?;
        let socket_inode = inode(&self.location.socket);
        signals::install(&self.location.socket, socket_inode);
        let watcher = Arc::clone(self);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(15));
                // Idle too long, or our socket was removed or replaced: let a fresh service take over.
                watcher.file_search.evict_idle();
                if watcher.claim_idle_shutdown() || inode(&watcher.location.socket) != socket_inode
                {
                    watcher.stop(socket_inode);
                }
            }
        });
        self.warm_search();
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    if let Some(guard) = Leave::admit(Arc::clone(self)) {
                        let service = Arc::clone(self);
                        if let Err(e) = std::thread::Builder::new().spawn(move || {
                            let _guard = guard;
                            service.serve(stream, socket_inode);
                        }) {
                            eprintln!("smcli-service: could not spawn connection thread: {e}");
                        }
                    } else {
                        self.reject_busy(stream);
                    }
                }
                // Out of descriptors: back off instead of spinning until one frees up.
                Err(e) if matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE)) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(_) => {}
            }
        }
        Ok(())
    }

    fn reject_busy(&self, mut stream: UnixStream) {
        // Never let a rejected client block the accept loop.
        if stream.set_nonblocking(true).is_ok() {
            let mut response = ServiceResponse::failure("busy", "Too many connections.");
            response.build = self.build.clone();
            if let Ok(data) = encode_line(&response) {
                let _ = stream.write_all(&data);
            }
        }
    }

    /// Removes the socket only while it is still ours, then exits without running libc exit handlers.
    fn stop(&self, socket_inode: Option<u64>) -> ! {
        if inode(&self.location.socket).is_some() && inode(&self.location.socket) == socket_inode {
            let _ = std::fs::remove_file(&self.location.socket);
        }
        // SAFETY: _exit is async-signal-safe and avoids running libc exit handlers while other threads work.
        unsafe { libc::_exit(0) }
    }

    fn serve(self: &Arc<Self>, stream: UnixStream, socket_inode: Option<u64>) {
        let mut connection = SocketConnection::from(stream);
        // SAFETY: getuid has no preconditions.
        if connection.peer_uid() != Some(unsafe { libc::getuid() }) {
            return;
        }
        let timeout = Duration::from_secs_f64(IO_TIMEOUT);
        let mut shutdown = false;
        let mut response = match connection.read_line(MAX_MESSAGE_BYTES, timeout) {
            Ok(None) => return,
            Ok(Some(line)) => match decode_line::<ServiceRequest>(&line) {
                Ok(request) => {
                    shutdown = request.op == Operation::Shutdown && request.v == VERSION;
                    self.dispatch(&request)
                }
                Err(_) => ServiceResponse::failure("bad_request", "Malformed request."),
            },
            Err(SocketError::TooLarge) => ServiceResponse::failure(
                "too_large",
                format!("Request exceeds {MAX_MESSAGE_BYTES} bytes."),
            ),
            Err(SocketError::Timeout) => ServiceResponse::failure(
                "timeout",
                format!("Request not received within {IO_TIMEOUT} s."),
            ),
            Err(_) => return,
        };
        response.build = self.build.clone();
        if let Ok(data) = encode_line(&response) {
            let _ = connection.write(&data, timeout);
        }
        if shutdown {
            let _state = self.lock();
            self.stop(socket_inode);
        }
    }

    fn dispatch(self: &Arc<Self>, request: &ServiceRequest) -> ServiceResponse {
        if request.v != VERSION {
            // A rejected version must not refresh idle time, or an old service never exits.
            return ServiceResponse::fail(
                smcli_core::service_protocol::FailureCode::Version,
                format!("Protocol version {VERSION} required."),
            );
        }
        let request = match Request::try_from(request) {
            Ok(request) => request,
            Err((code, message)) => return ServiceResponse::fail(code, message),
        };
        let result = match request {
            Request::Search(search) => return self.search(search),
            Request::Embed(embed) => return self.embed(embed),
            Request::Context(context) => return self.context(&context.directory),
            Request::Files(query) => return self.files(|f| f.search(query, false)),
            Request::Grep(query) => return self.files(|f| f.search(query, true)),
            Request::Complete(query) => return self.files(|f| f.complete_query(query)),
            Request::Select(SelectQuery::Command {
                command,
                expanded_command,
                directory,
                mode,
                query,
                config,
            }) => {
                return self.select_command(
                    command,
                    expanded_command,
                    directory,
                    mode,
                    query,
                    config,
                );
            }
            Request::Select(file) => return self.files(|f| f.select_file(file)),
            Request::Ping | Request::Shutdown => {
                self.touch();
                let mut response = ServiceResponse::new(true);
                response.pid = Some(std::process::id() as i32);
                response.indexes = Some(self.file_search.instances());
                return response;
            }
            Request::Record(record) => self.record(record),
            Request::Suggest(ranked) => self.ranked(ranked, false),
            Request::Pick(ranked) => self.ranked(ranked, true),
        };
        result.unwrap_or_else(|e| {
            ServiceResponse::failure(FailureCode::Failed.as_str(), e.to_string())
        })
    }

    /// Runs a file operation outside `state`, keeping the service alive while it works.
    fn files(&self, work: impl FnOnce(&FileSearch) -> ServiceResponse) -> ServiceResponse {
        self.touch();
        let response = work(&self.file_search);
        self.touch();
        response
    }

    fn context(&self, directory: &str) -> ServiceResponse {
        self.touch();
        let mut response = ServiceResponse::new(true);
        response.context = Some(self.contexts.context(directory));
        response
    }

    fn ranking_context(
        &self,
        directory: &str,
        session: Option<String>,
        ranking_off: Option<&str>,
    ) -> RankingContext {
        let off = ranking_off.filter(|s| s.len() <= 256);
        RankingContext::new(&self.contexts.context(directory), session, off)
    }

    /// Another process (a fallback record, an import, prune) changed the database: rebuild on next use.
    fn refresh(state: &mut State) -> Result<()> {
        let version = data_version(&state.db)?;
        if version != state.data_version {
            state.data_version = version;
            state.index = None;
            state.corpus = None;
            state.corpus_generation += 1;
        }
        Ok(())
    }

    fn current_index<'a>(&self, state: &'a mut State) -> Result<&'a mut SuggestionIndex> {
        Self::refresh(state)?;
        if state.index.is_none() {
            let runs = self.history.runs(&self.user, &state.db)?;
            let picks = self.history.picks(5_000, &state.db)?;
            state.index = Some(SuggestionIndex::new(runs, picks));
        }
        Ok(state.index.as_mut().unwrap())
    }

    /// Acknowledged only after the insert commits. A retried event ID is acknowledged again without a new row.
    fn record(self: &Arc<Self>, record: RecordQuery) -> Result<ServiceResponse> {
        let RecordQuery {
            event,
            command,
            shell,
            session,
            directory,
            exit_code,
            expanded_command,
            started_at,
            ended_at,
            pipestatus,
            native_file,
            config,
            shell_path,
        } = record;
        let filter = CaptureFilter::new(&(SmcliConfig::load(&config)?))?;
        if !filter.allows_run(&command, expanded_command.as_deref(), &directory) {
            let mut response = ServiceResponse::new(true);
            response.event = Some(event.clone());
            response.duplicate = Some(false);
            return Ok(response);
        }
        let mut state = self.lock();
        state.last_activity = Instant::now();
        Self::refresh(&mut state)?;
        let started = started_at.unwrap_or_else(now);
        let run = NewRun {
            command: &command,
            expanded_command: expanded_command.as_deref(),
            shell: &shell,
            directory: &directory,
            exit_code,
            session: &session,
            started_at: Some(started),
            ended_at,
            pipestatus: pipestatus.clone(),
            event: Some(event.clone()),
        };
        let inserted =
            self.history
                .append(&run, native_file.as_deref().unwrap_or(""), Some(&state.db))?;
        if inserted {
            state.history_revision += 1;
            let run = Run {
                command: command.clone(),
                expanded_command: expanded_command.clone(),
                directory: directory.clone(),
                started_at: started,
                exit_code,
                session: session.clone(),
            };
            if let Some(index) = state.index.as_mut() {
                if !index.add(&run) {
                    state.index = None;
                }
            }
            // The corpus is updated in place (a rebuild is slow at 100k runs); an unused one just stays valid.
            if let Some(corpus) = state.corpus.as_mut() {
                corpus.state.add(&run);
                state.corpus_generation += 1;
            }
        }
        let mut response = ServiceResponse::new(true);
        response.event = Some(event.clone());
        response.duplicate = Some(!inserted);
        if inserted && let Some(program) = recorded_program(&command, expanded_command.as_deref()) {
            // Off the reply path: sync the command index in the background when the program
            // is unknown or this shell's PATH was not synced yet.
            drop(state);
            self.maybe_sync_commands(program, shell_path, config);
        }
        Ok(response)
    }

    /// Spawn a background sync unless one is running or the program is known on this PATH.
    fn maybe_sync_commands(
        self: &Arc<Self>,
        program: String,
        shell_path: Option<String>,
        config: PathBuf,
    ) {
        let shell_path = smcli_core::service_protocol::shell_path_snapshot(shell_path.as_deref())
            .unwrap_or_default();
        let absent = {
            let sync = self.command_sync.lock().unwrap_or_else(|e| e.into_inner());
            if sync.running {
                return;
            }
            sync.absent.contains(&program)
        };
        let newly_installed = absent
            && !smcli_search::tldr::installed(&HashSet::from([program.clone()]), &shell_path)
                .is_empty();
        {
            let mut sync = self.command_sync.lock().unwrap_or_else(|e| e.into_inner());
            if sync.running
                || (sync
                    .checked
                    .get(&shell_path)
                    .is_some_and(|set| set.contains(&program))
                    && !newly_installed)
            {
                return;
            }
            sync.running = true;
        }
        let service = Arc::clone(self);
        if std::thread::Builder::new()
            .spawn(move || service.finish_sync(shell_path, config))
            .is_err()
        {
            self.command_sync
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .running = false;
        }
    }

    /// Compute the wanted set — (OS-shipped ∪ captured-history programs) ∩ this PATH — and sync
    /// the index to it: add missing programs with examples (never delete), and
    /// remember example-less programs so repeat captures skip the lookup.
    /// A missing index means no `@@` build has happened yet; that build covers history-seen
    /// programs, so nothing is remembered here and the next capture retries.
    fn finish_sync(&self, shell_path: String, config: PathBuf) {
        let result = (|| -> Result<()> {
            let Ok(_searching) = self.searching.try_lock() else {
                return Ok(());
            };
            let platform = smcli_search::tldr::current_platform();
            let Some(sources) = smcli_search::commands::bundled_sources() else {
                return Ok(());
            };
            let refs = smcli_search::commands::source_refs(&sources);
            let engine = self.current_engine(&config)?;
            let index = self.command_index_locked(&engine, &refs);
            if !index.path().exists() {
                return Ok(());
            }
            let mut wanted = smcli_search::commands::os_programs(
                &smcli_search::commands::system_dirs(),
                &shell_path,
            );
            let runs = self
                .history
                .runs(&self.user, &self.history.open_connection()?)?;
            let history: HashSet<String> = runs
                .iter()
                .filter_map(|run| recorded_program(&run.command, run.expanded_command.as_deref()))
                .collect();
            wanted.extend(smcli_search::tldr::installed(&history, &shell_path));
            let (indexed, empty) = smcli_search::commands::sync(&index, &refs, platform, &wanted)?;
            let mut sync = self.command_sync.lock().unwrap_or_else(|e| e.into_inner());
            sync.known = indexed.union(&empty).cloned().collect();
            sync.absent = history.difference(&sync.known).cloned().collect();
            sync.known.extend(history.iter().cloned());
            if sync.checked.len() >= 16 && !sync.checked.contains_key(&shell_path) {
                sync.checked.clear();
            }
            sync.checked.insert(shell_path, history);
            Ok(())
        })();
        self.command_sync
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .running = false;
        // A failed sync stays unremembered (known/checked untouched) so the next capture retries.
        let _ = result;
    }

    /// Caller holds `searching` through every use of the returned model-owning index.
    fn command_index_locked(
        &self,
        engine: &HistorySearch,
        sources: &[&dyn CommandSource],
    ) -> Arc<CommandIndex> {
        let index = CommandIndex::new(engine.directory.clone(), engine.potion.clone(), sources);
        let mut sync = self.command_sync.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = &sync.index
            && cached.index_name() == index.index_name()
        {
            return Arc::clone(cached);
        }
        let index = Arc::new(index);
        sync.index = Some(Arc::clone(&index));
        index
    }

    fn embed(&self, embed: EmbedQuery) -> ServiceResponse {
        let _searching = self.searching.lock().unwrap_or_else(|e| e.into_inner());
        self.touch();
        let EmbedQuery {
            query,
            commands,
            command,
            shell_path,
            config,
        } = embed;
        let result = (|| -> Result<ServiceResponse> {
            let engine = self.current_engine(&config)?;
            let sources = smcli_search::commands::bundled_sources()
                .ok_or_else(|| anyhow::anyhow!("command example sources unavailable"))?;
            let refs = smcli_search::commands::source_refs(&sources);
            let index = self.command_index_locked(&engine, &refs);
            if commands {
                let runs = self
                    .history
                    .runs(&self.user, &self.history.open_connection()?)?;
                let programs = runs
                    .iter()
                    .filter_map(|run| {
                        recorded_program(&run.command, run.expanded_command.as_deref())
                    })
                    .collect();
                let path = smcli_core::service_protocol::shell_path_snapshot(shell_path.as_deref())
                    .unwrap_or_default();
                smcli_search::commands::prepare(
                    &index,
                    &refs,
                    smcli_search::tldr::current_platform(),
                    &path,
                    &programs,
                    false,
                    command.as_deref(),
                )?;
            }
            let mut response = ServiceResponse::new(true);
            if !query.is_empty() {
                response.embedding = engine.potion.embed(&[query.to_owned()]).into_iter().next();
                response.model = Some(index.index_name());
            }
            Ok(response)
        })();
        self.touch();
        result.unwrap_or_else(|e| ServiceResponse::failure("failed", e.to_string()))
    }

    /// Suggest, and the picker's first draw (this directory's suggestions, then all history by last run).
    /// Directory context is read before taking `state`, so a record never waits behind discovery.
    fn ranked(&self, ranked: Ranked, pick: bool) -> Result<ServiceResponse> {
        let Ranked {
            directory,
            limit,
            prefix,
            session,
            ranking_off,
            home,
            config,
        } = ranked;
        let ignore = match config {
            Some(config) => {
                let caller = self.caller(home, config, None, None, None, None, None);
                // Ranking evidence is best-effort: a broken ignoreFile fails file search loudly, not suggestions.
                smcli_core::config::FileIgnore::load(&caller.config, &caller.home).unwrap_or(None)
            }
            None => None,
        };
        let mut context = self.ranking_context(&directory, session, ranking_off.as_deref());
        context.local = pick;
        let root = FileSearch::root(&directory);
        if context.uses(Signal::Tests) {
            if let Some(root) = &root {
                context
                    .candidates
                    .extend(crate::test_candidates::test_candidates(
                        &self.file_search,
                        root,
                        ignore.as_ref(),
                    ));
            }
        }
        let evidence = root.and_then(|root| {
            let index = self.file_search.ready(&root)?;
            Some(crate::file_search::evidence::IndexEvidence(
                index,
                ignore,
                root.into(),
            ))
        });
        let presence = |commands: &[String]| {
            smcli_search::command_file_presence(commands, &directory, evidence.as_ref().unwrap())
        };
        let git = |commands: &[String]| {
            smcli_search::command_git_activity(commands, &directory, evidence.as_ref().unwrap())
        };
        let idents = |commands: &[String]| {
            crate::file_search::evidence::identifier_flags(evidence.as_ref().unwrap(), commands)
        };
        let (index, recent) = self.suggestion_snapshot(&prefix, &context, pick)?;
        let mut response = ServiceResponse::new(true);
        response.suggestions = Some(
            index.suggestions_with_evidence(
                &directory,
                &prefix,
                limit as usize,
                now(),
                Some(&context),
                evidence
                    .as_ref()
                    .map(|_| &presence as &dyn Fn(&[String]) -> Vec<bool>),
                evidence
                    .as_ref()
                    .map(|_| &idents as &dyn Fn(&[String]) -> Vec<(bool, bool)>),
                evidence
                    .as_ref()
                    .map(|_| &git as &dyn Fn(&[String]) -> Vec<f64>),
            ),
        );
        if let Some(recent) = recent {
            response.recent_entries = Some(
                recent
                    .iter()
                    .map(|key| smcli_core::entry::SearchEntry::from_key(key))
                    .collect(),
            );
            response.recent = Some(
                recent
                    .iter()
                    .map(|key| smcli_core::entry::command_parts(key).0)
                    .collect(),
            );
        }
        Ok(response)
    }

    fn suggestion_snapshot(
        &self,
        prefix: &str,
        context: &RankingContext,
        pick: bool,
    ) -> Result<(SuggestionIndex, Option<Vec<String>>)> {
        let mut state = self.lock();
        state.last_activity = Instant::now();
        let index = self.current_index(&mut state)?;
        Ok((
            index.snapshot(prefix, Some(context)),
            pick.then(|| index.recent()),
        ))
    }

    /// Remembers which suggestion or search result the user chose for what they typed. Best effort for the picker.
    fn select_command(
        &self,
        command: String,
        expanded_command: Option<String>,
        directory: String,
        mode: String,
        query: String,
        config: PathBuf,
    ) -> ServiceResponse {
        let command = smcli_core::entry::command_key(&command, expanded_command.as_deref());
        let mut state = self.lock();
        state.last_activity = Instant::now();
        let result = (|| -> Result<()> {
            // An unreadable config records nothing rather than skipping the filter.
            let filter = CaptureFilter::new(&(SmcliConfig::load(&config)?))?;
            Self::refresh(&mut state)?;
            let time = now();
            if self.history.record_pick(
                &query, &command, &mode, &directory, &filter, time, &state.db,
            )? {
                if let Some(index) = state.index.as_mut() {
                    index.add_pick(&query, &command, Some(&directory), time);
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => ServiceResponse::new(true),
            Err(e) => ServiceResponse::failure("failed", e.to_string()),
        }
    }

    fn current_engine(&self, config: &Path) -> Result<Arc<HistorySearch>> {
        self.load_engine(config, || {})
    }

    fn model_id(&self, config: &SmcliConfig) -> Result<ModelId> {
        let files = Potion::model_files(config.potion_path.as_deref().map(Path::new))?;
        let directory = std::fs::canonicalize(files[2].parent().unwrap())?;
        let before = FileStats::read(&files)?;
        let mut ids = self.model_ids.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((stats, model)) = ids.get(&directory)
            && *stats == before
        {
            return Ok(model.clone());
        }
        let model = Potion::describe(config.potion_path.as_deref().map(Path::new))?;
        if FileStats::read(&files)? == before {
            ids.insert(directory, (before, model.clone()));
        } else {
            ids.remove(&directory);
        }
        Ok(model)
    }

    fn load_engine(&self, path: &Path, before_build: impl FnOnce()) -> Result<Arc<HistorySearch>> {
        let config = SmcliConfig::load(path)?;
        let model = self.model_id(&config)?;
        {
            let mut state = self.lock();
            if let Some((current, engine)) = &state.engine
                && *current == model
            {
                return Ok(Arc::clone(engine));
            }
            if state.model_lock.is_none() {
                state.model_lock = Some(
                    smcli_search::model_lock(&self.history, Duration::ZERO)?.ok_or_else(|| {
                        anyhow::anyhow!("the model is in use by smcli reindex or smcli init")
                    })?,
                );
            }
            let mut sync = self.command_sync.lock().unwrap_or_else(|e| e.into_inner());
            sync.index = None;
            sync.known.clear();
            sync.absent.clear();
            sync.checked.clear();
            // Free the old model before loading the new one, so two are never resident; callers hold `searching`.
            state.engine = None;
        }
        before_build();
        let potion = match &config.potion_path {
            Some(path) => Potion::from_dir(Path::new(path))?,
            None => Potion::bundled()?,
        };
        let engine = Arc::new(HistorySearch::new(index_directory(&self.history), potion));
        if engine.potion.model_id() == model {
            self.lock().engine = Some((model, Arc::clone(&engine)));
        }
        Ok(engine)
    }

    /// Loads the embedding model in the background so the first search doesn't pay for it; a search waits on `searching`.
    fn warm_search(self: &Arc<Self>) {
        let service = Arc::clone(self);
        std::thread::spawn(move || {
            let _searching = service.searching.lock();
            let caller = CallerContext::from_request(
                &ServiceRequest::new(Operation::Search),
                &service.launch,
            );
            let _ = service.current_engine(&caller.config);
        });
    }

    /// Blocks this connection's thread, not `state`, for the length of the search.
    fn search(&self, search: SearchQuery) -> ServiceResponse {
        let _searching = self.searching.lock().unwrap_or_else(|e| e.into_inner());
        self.touch();
        let SearchQuery {
            query,
            directory,
            limit,
            filter,
            home,
            config,
            session,
            histfile,
            shell,
            path,
            ranking_off,
        } = search;
        let caller = self.caller(
            home,
            config,
            session.clone(),
            histfile,
            shell,
            path.clone(),
            ranking_off.clone(),
        );
        let result = (|| -> Result<ServiceResponse> {
            let context = self.ranking_context(&directory, session.clone(), ranking_off.as_deref());
            let project = context
                .project_root
                .clone()
                .filter(|_| context.uses(Signal::Project));
            let engine = self.current_engine(&caller.config)?;
            let signals = {
                let mut state = self.lock();
                Self::refresh(&mut state)?;
                let index = self.current_index(&mut state)?;
                let mut signals = SearchSignals {
                    picks: index.picks().clone(),
                    shell_path: smcli_core::service_protocol::shell_path_snapshot(path.as_deref()),
                    directory: Some(directory.clone()),
                    ..Default::default()
                };
                if context.uses(Signal::Transition)
                    && let Some(previous) =
                        session.as_deref().and_then(|s| index.previous_command(s))
                {
                    signals.followers = index.following(&previous);
                    signals.previous = Some(previous);
                }
                signals.context = Some(context.clone());
                signals
            };
            // Lock before reading the corpus so prune cannot leave a stale snapshot in the index.
            let lock = engine.lock_index(20)?;
            // Read native history files and stats outside `state` so records don't wait on I/O.
            let kind = context.kind().map(String::from);
            let (entries, programs, generation) =
                self.current_corpus(&caller, &directory, project.as_deref(), kind.as_deref())?;
            // Best-effort, as in `ranked`: a broken ignoreFile must not fail search.
            let ignore =
                smcli_core::config::FileIgnore::load(&caller.config, &caller.home).unwrap_or(None);
            let evidence = FileSearch::root(&directory).and_then(|root| {
                let index = self.file_search.ready(&root)?;
                Some(crate::file_search::evidence::IndexEvidence(
                    index,
                    ignore,
                    root.into(),
                ))
            });
            // Bundled sources are fixed for this binary, so a cached index for this model is current; parsing them costs ~5MB per search.
            let cached = self
                .command_sync
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .index
                .clone()
                .filter(|index| {
                    index.model == engine.potion.model_id() && index.directory == engine.directory
                });
            let command_index = cached.or_else(|| {
                smcli_search::commands::bundled_sources().map(|sources| {
                    let refs = smcli_search::commands::source_refs(&sources);
                    self.command_index_locked(&engine, &refs)
                })
            });
            let hits = engine.search_with_command_index(
                &query,
                &entries,
                limit as usize,
                &filter,
                Some(&programs),
                &signals,
                now(),
                evidence
                    .as_ref()
                    .map(|e| e as &dyn smcli_search::ProjectEvidence),
                lock.as_ref(),
                command_index.as_deref(),
                generation,
            )?;
            let mut response = ServiceResponse::new(true);
            response.hits = Some(hits);
            Ok(response)
        })();
        result.unwrap_or_else(|e| ServiceResponse::failure("failed", e.to_string()))
    }

    /// The caller's view of the environment: its HISTFILE and SHELL pick the native history files.
    /// Copies of the corpus entries and programs, so the search runs outside `state`.
    // shortcut: copies the corpus per search; share it (Arc + copy-on-record) if it shows up in profiles.
    fn caller(
        &self,
        home: Option<String>,
        config: PathBuf,
        session: Option<String>,
        histfile: Option<String>,
        shell: Option<String>,
        path: Option<String>,
        ranking_off: Option<String>,
    ) -> CallerContext {
        let mut request = ServiceRequest::new(Operation::Search);
        request.home = home;
        request.config = Some(config.to_string_lossy().into_owned());
        request.session = session;
        request.histfile = histfile;
        request.login_shell = shell;
        request.shell_path = path;
        request.ranking_off = ranking_off;
        CallerContext::from_request(&request, &self.launch)
    }

    fn current_corpus(
        &self,
        caller: &CallerContext,
        directory: &str,
        project: Option<&str>,
        kind: Option<&str>,
    ) -> Result<(
        HashMap<String, SearchEntry>,
        HashMap<String, HashSet<String>>,
        Option<u64>,
    )> {
        self.build_corpus(caller, directory, project, kind, || {})
    }

    fn build_corpus(
        &self,
        caller: &CallerContext,
        directory: &str,
        project: Option<&str>,
        kind: Option<&str>,
        before_publish: impl FnOnce(),
    ) -> Result<(
        HashMap<String, SearchEntry>,
        HashMap<String, HashSet<String>>,
        Option<u64>,
    )> {
        let files = history_files(caller.home(), &caller.native_env())?;
        let stamp: Vec<String> = files
            .iter()
            .map(|f| {
                let meta = std::fs::metadata(&f.path).ok();
                format!(
                    "{} {:?}",
                    f.path.display(),
                    meta.map(|m| (m.len(), m.mtime(), m.mtime_nsec(), m.dev(), m.ino()))
                )
            })
            .collect();
        let version = {
            let mut state = self.lock();
            Self::refresh(&mut state)?;
            if let Some(c) = state.corpus.as_ref().filter(|c| {
                c.state.directory == directory
                    && c.state.project.as_deref() == project
                    && c.state.kind.as_deref() == kind
                    && c.native == stamp
                    && c.built.elapsed() < Duration::from_secs(300)
            }) {
                return Ok((
                    c.state.entries.clone(),
                    c.state.programs.clone(),
                    Some(state.corpus_generation),
                ));
            }
            (state.data_version, state.history_revision)
        };
        let native: Vec<String> = files
            .iter()
            .filter_map(|f| f.read().ok())
            .flatten()
            .collect();
        let as_of = now();
        let captured = self
            .history
            .command_stats(Some(directory), project, kind, as_of)?;
        let mut corpus = CorpusState::new(captured, &native, directory, project, as_of);
        corpus.kind = kind.map(String::from);
        let copies = (corpus.entries.clone(), corpus.programs.clone());
        before_publish();
        let mut state = self.lock();
        Self::refresh(&mut state)?;
        // Never replace an updated cache with a snapshot taken before a committed record.
        let mut generation = None;
        if (state.data_version, state.history_revision) == version {
            state.corpus = Some(SearchCorpus {
                native: stamp,
                built: Instant::now(),
                state: corpus,
            });
            state.corpus_generation += 1;
            generation = Some(state.corpus_generation);
        }
        // An unpublished snapshot has no generation, so the engine always syncs it.
        Ok((copies.0, copies.1, generation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    struct Fixture {
        service: Arc<Service>,
        home: PathBuf,
    }
    impl Fixture {
        fn new() -> Self {
            Self::with_idle(Duration::from_secs(600))
        }
        fn with_idle(idle: Duration) -> Self {
            let home = std::env::temp_dir().join(format!(
                "smcli-service-c-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&home).unwrap();
            let history = CapturedHistory::new(home.join("history.db"));
            let environment = HashMap::from([
                ("HOME".into(), home.to_string_lossy().into_owned()),
                (
                    "SMCLI_CONFIG".into(),
                    home.join("config.toml").to_string_lossy().into_owned(),
                ),
            ]);
            let location = ServiceLocation::new(&history.path, &environment);
            let mut launch = LaunchSettings::from_env(&environment);
            launch.idle = idle;
            let service = Service::new(history, location, launch).unwrap();
            Self { service, home }
        }
        fn request(&self, op: Operation) -> ServiceRequest {
            let mut r = ServiceRequest::new(op);
            r.directory = Some(self.home.to_string_lossy().into_owned());
            r.config = Some(self.home.join("config.toml").to_string_lossy().into_owned());
            r.home = Some(self.home.to_string_lossy().into_owned());
            r
        }
        fn copy_model(&self, name: &str) -> PathBuf {
            let directory = self.home.join(name);
            std::fs::create_dir(&directory).unwrap();
            let files = Potion::model_files(None).unwrap();
            for (source, name) in
                files
                    .iter()
                    .zip(["config.json", "tokenizer.json", "model.safetensors"])
            {
                std::fs::copy(source, directory.join(name)).unwrap();
            }
            directory
        }
        fn use_model(&self, directory: &Path) {
            std::fs::write(
                self.home.join("config.toml"),
                format!("{{\"potionPath\":\"{}\"}}", directory.display()),
            )
            .unwrap();
        }
        fn search(&self) -> ServiceResponse {
            let mut r = self.request(Operation::Search);
            r.query = Some("list files".into());
            let response = self.service.dispatch(&r);
            assert!(response.ok, "{response:?}");
            response
        }
        fn command_index(&self, sources: &[&dyn CommandSource]) -> Arc<CommandIndex> {
            let _searching = self.service.searching.lock().unwrap();
            let request = self.request(Operation::Embed);
            let engine = self
                .service
                .current_engine(&self.config_path(&request))
                .unwrap();
            self.service.command_index_locked(&engine, sources)
        }
        fn config_path(&self, request: &ServiceRequest) -> PathBuf {
            PathBuf::from(request.config.clone().unwrap())
        }
        fn as_record(&self, request: &ServiceRequest) -> RecordQuery {
            match Request::try_from(request) {
                Ok(Request::Record(record)) => record,
                other => panic!("{other:?}"),
            }
        }
        fn as_caller(&self, request: &ServiceRequest) -> CallerContext {
            CallerContext::from_request(request, &self.service.launch)
        }
        fn as_ranked(&self, request: &ServiceRequest) -> (Ranked, bool) {
            match Request::try_from(request) {
                Ok(Request::Suggest(ranked)) => (ranked, false),
                Ok(Request::Pick(ranked)) => (ranked, true),
                other => panic!("{other:?}"),
            }
        }
        fn record(&self) {
            let mut r = self.request(Operation::Record);
            r.event = Some("01234567-89ab-4cde-8012-3456789abcde".into());
            r.command = Some("echo concurrent".into());
            r.shell = Some("zsh".into());
            r.session = Some("test".into());
            r.exit_code = Some(0);
            self.service.record(self.as_record(&r)).unwrap();
            assert_eq!(self.service.lock().history_revision, 1);
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    #[test]
    fn embed_returns_vector_and_command_index_name() {
        let f = Fixture::new();
        let mut r = f.request(Operation::Embed);
        r.query = Some("list files".into());
        let response = f.service.dispatch(&r);
        assert!(response.ok, "{response:?}");
        let state = f.service.lock();
        let engine = &state.engine.as_ref().unwrap().1;
        let vector = response.embedding.unwrap();
        assert_eq!(vector.len(), engine.potion.dimension());
        assert!(vector.iter().all(|v| v.is_finite()));
        let sources = smcli_search::commands::bundled_sources().unwrap();
        let refs = smcli_search::commands::source_refs(&sources);
        assert_eq!(
            response.model,
            Some(
                CommandIndex::new(engine.directory.clone(), engine.potion.clone(), &refs)
                    .index_name()
            )
        );
    }

    #[test]
    fn embed_without_query_is_bad_request() {
        let f = Fixture::new();
        let response = f.service.dispatch(&f.request(Operation::Embed));
        assert!(!response.ok);
        assert_eq!(response.error.unwrap().code, "bad_request");
        assert!(f.service.lock().engine.is_none());
    }

    #[test]
    fn older_versions_rejected_end_to_end() {
        let f = Fixture::new();
        for fixture in [
            include_str!("../../smcli-core/tests/fixtures/service_protocol/requests.jsonl"),
            include_str!("../../smcli-core/tests/fixtures/service_protocol/requests-v2.jsonl"),
            include_str!("../../smcli-core/tests/fixtures/service_protocol/requests-v3.jsonl"),
        ] {
            for line in fixture.lines() {
                let request = smcli_core::service_protocol::decode_line(line.as_bytes()).unwrap();
                let response = f.service.dispatch(&request);
                assert_eq!(response.error.unwrap().code, "version", "{line}");
            }
        }
    }

    #[test]
    fn missing_config_is_bad_request() {
        let f = Fixture::new();
        for op in [
            Operation::Record,
            Operation::Select,
            Operation::Search,
            Operation::Suggest,
            Operation::Pick,
            Operation::Embed,
        ] {
            let mut request = ServiceRequest::new(op);
            request.directory = Some("/tmp".into());
            request.query = Some("x".into());
            request.command = Some("ls".into());
            request.shell = Some("zsh".into());
            request.session = Some("s".into());
            request.exit_code = Some(0);
            request.event = Some("e".into());
            request.mode = Some("suggest".into());
            let response = f.service.dispatch(&request);
            assert_eq!(response.error.unwrap().code, "bad_request", "{op:?}");
        }
    }

    #[test]
    fn command_bridge_search_uses_current_index_without_building_it() {
        let f = Fixture::new();
        let histfile = f.home.join("bridge_history");
        std::fs::write(
            &histfile,
            "git reset --soft HEAD~1\ngit status\ngit commit -m update\n",
        )
        .unwrap();
        let mut request = f.request(Operation::Search);
        request.query = Some("undo last commit".into());
        request.histfile = Some(histfile.to_string_lossy().into_owned());
        request.shell = Some("zsh".into());
        let sources = smcli_search::commands::bundled_sources().unwrap();
        let refs = smcli_search::commands::source_refs(&sources);
        let index = f.command_index(&refs);
        assert!(!index.path().exists());
        assert!(f.service.dispatch(&request).ok);
        assert!(
            !index.path().exists(),
            "ordinary search never builds the command index"
        );
        index
            .add_all(&[smcli_core::command_source::CommandExample {
                program: "git".into(),
                description: "undo last commit".into(),
                template: "git reset --soft {{revision}}".into(),
                source: "fixture".into(),
            }])
            .unwrap();
        let response = f.service.dispatch(&request);
        assert!(response.ok, "{response:?}");
        let hits = response.hits.unwrap();
        assert_eq!(hits[0].command, "git reset --soft HEAD~1");
        assert!(
            hits[0]
                .why
                .as_ref()
                .unwrap()
                .iter()
                .any(|reason| reason == "command-index affinity")
        );
        assert!(hits.iter().all(|hit| !hit.command.contains("{{")));
    }

    #[test]
    fn service_uses_caller_home_and_histfile() {
        let f = Fixture::new();
        let caller = std::env::temp_dir().join(format!("smcli-caller-home-{}", std::process::id()));
        std::fs::create_dir_all(&caller).unwrap();
        let histfile = caller.join("caller.zsh_history");
        std::fs::write(&histfile, "zzcaller-only-hist\n").unwrap();
        std::fs::write(f.home.join(".zsh_history"), "zzlaunch-only-hist\n").unwrap();
        let mut request = f.request(Operation::Search);
        request.query = Some("zzcaller-only-hist".into());
        request.home = Some(caller.to_string_lossy().into_owned());
        request.histfile = Some(histfile.to_string_lossy().into_owned());
        request.login_shell = Some("/bin/zsh".into());
        request.limit = Some(10);
        let response = f.service.dispatch(&request);
        assert!(response.ok, "{response:?}");
        let commands: Vec<_> = response
            .hits
            .unwrap()
            .iter()
            .map(|hit| hit.command.clone())
            .collect();
        assert!(
            commands
                .iter()
                .any(|command| command == "zzcaller-only-hist"),
            "{commands:?}"
        );
        assert!(
            commands
                .iter()
                .all(|command| command != "zzlaunch-only-hist"),
            "{commands:?}"
        );
        let _ = std::fs::remove_dir_all(caller);
    }

    #[test]
    fn embed_commands_mode_builds_then_ensures_program() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let bin = f.home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let mut r = f.request(Operation::Embed);
        r.query = Some("".into());
        r.mode = Some("commands".into());
        r.shell_path = Some(bin.to_string_lossy().into_owned());
        let response = f.service.dispatch(&r);
        assert!(response.ok, "{response:?}");
        assert!(response.embedding.is_none());
        let index = f
            .service
            .command_sync
            .lock()
            .unwrap()
            .index
            .clone()
            .unwrap();
        assert!(index.path().exists());
        assert!(!index.programs().unwrap().contains("jq"));
        std::fs::write(bin.join("jq"), "").unwrap();
        std::fs::set_permissions(bin.join("jq"), std::fs::Permissions::from_mode(0o755)).unwrap();
        r.command = Some("jq".into());
        let response = f.service.dispatch(&r);
        assert!(response.ok, "{response:?}");
        assert!(index.examples("jq").unwrap().is_some());
    }

    #[test]
    fn background_sync_skips_while_searching_held() {
        let f = Fixture::new();
        let _searching = f.service.searching.lock().unwrap();
        f.service.command_sync.lock().unwrap().running = true;
        f.service
            .finish_sync(String::new(), f.config_path(&f.request(Operation::Record)));
        let sync = f.service.command_sync.lock().unwrap();
        assert!(!sync.running);
        assert!(sync.index.is_none());
        assert!(sync.checked.is_empty());
        assert!(f.service.lock().engine.is_none());
    }

    #[test]
    fn embed_does_not_deadlock_with_background_sync() {
        let f = Fixture::new();
        let service = Arc::clone(&f.service);
        let mut r = f.request(Operation::Embed);
        r.query = Some("list files".into());
        r.mode = Some("commands".into());
        r.shell_path = Some(f.home.to_string_lossy().into_owned());
        let (tx, rx) = std::sync::mpsc::channel();
        let background = Arc::clone(&service);
        let sync_request = r.clone();
        let sync = std::thread::spawn(move || {
            background.finish_sync(
                String::new(),
                PathBuf::from(sync_request.config.clone().unwrap()),
            )
        });
        let embed = std::thread::spawn(move || {
            tx.send(service.dispatch(&r)).unwrap();
        });
        let response = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("embed deadlocked with sync");
        assert!(response.ok, "{response:?}");
        embed.join().unwrap();
        sync.join().unwrap();
    }

    #[test]
    fn load_engine_refuses_while_model_lock_held() {
        let f = Fixture::new();
        let lock = smcli_search::model_lock(&f.service.history, Duration::ZERO)
            .unwrap()
            .unwrap();
        let mut r = f.request(Operation::Embed);
        r.query = Some("list files".into());
        let response = f.service.dispatch(&r);
        assert!(!response.ok);
        assert!(response.error.unwrap().message.contains("model is in use"));
        r.op = Operation::Search;
        let response = f.service.dispatch(&r);
        assert!(!response.ok);
        assert!(response.error.unwrap().message.contains("model is in use"));
        assert!(f.service.lock().engine.is_none());
        drop(lock);
        r.op = Operation::Embed;
        assert!(f.service.dispatch(&r).ok);
        assert!(
            smcli_search::model_lock(&f.service.history, Duration::ZERO)
                .unwrap()
                .is_none()
        );
        // A reload must reuse the process's descriptor, rather than conflict with its own lock.
        f.service.lock().engine = None;
        assert!(f.service.dispatch(&r).ok);
    }

    #[test]
    fn model_switch_drops_cached_command_index() {
        let f = Fixture::new();
        let mut r = f.request(Operation::Embed);
        r.query = Some("list files".into());
        let first = f.service.dispatch(&r);
        assert!(first.ok, "{first:?}");
        let old = Arc::downgrade(
            f.service
                .command_sync
                .lock()
                .unwrap()
                .index
                .as_ref()
                .unwrap(),
        );
        let model = f.copy_model("other-model");
        let tokenizer = model.join("tokenizer.json");
        let text = std::fs::read_to_string(&tokenizer).unwrap();
        std::fs::write(
            &tokenizer,
            text.replace("\"max_length\":8192", "\"max_length\":8193"),
        )
        .unwrap();
        f.use_model(&model);
        {
            let mut sync = f.service.command_sync.lock().unwrap();
            sync.known.insert("stale".into());
            sync.checked.insert("stale".into(), HashSet::new());
        }
        f.service
            .load_engine(&f.config_path(&r), || {
                assert!(
                    old.upgrade().is_none(),
                    "old command index retains its model"
                );
                let sync = f.service.command_sync.lock().unwrap();
                assert!(sync.known.is_empty());
                assert!(sync.checked.is_empty());
            })
            .unwrap();
        let second = f.service.dispatch(&r);
        assert!(second.ok, "{second:?}");
        assert_ne!(first.model, second.model);
        assert_eq!(
            second.model,
            Some(
                f.service
                    .command_sync
                    .lock()
                    .unwrap()
                    .index
                    .as_ref()
                    .unwrap()
                    .index_name()
            )
        );
        let old = Arc::downgrade(
            f.service
                .command_sync
                .lock()
                .unwrap()
                .index
                .as_ref()
                .unwrap(),
        );
        std::fs::write(f.home.join("config.toml"), "{}").unwrap();
        let third = f.service.dispatch(&r);
        assert!(third.ok, "{third:?}");
        assert_eq!(third.model, first.model);
        assert!(old.upgrade().is_none());
    }

    #[test]
    fn busy_response_includes_service_build() {
        use std::io::BufRead;
        let f = Fixture::new();
        assert!(f.service.build.is_some());
        let (server, client) = UnixStream::pair().unwrap();
        f.service.reject_busy(server);
        let mut line = String::new();
        std::io::BufReader::new(client)
            .read_line(&mut line)
            .unwrap();
        let response: ServiceResponse = decode_line(line.as_bytes()).unwrap();
        assert!(!response.ok);
        assert_eq!(response.build, f.service.build);
        assert!(line.contains("busy"));
    }

    #[test]
    fn idle_shutdown_waits_for_admitted_work() {
        let f = Fixture::with_idle(Duration::from_millis(30));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let service = Arc::clone(&f.service);
        let work = std::thread::spawn(move || {
            let _guard = Leave::admit(service).unwrap();
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        ready_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(60));
        assert!(!f.service.claim_idle_shutdown());
        release_tx.send(()).unwrap();
        work.join().unwrap();
        assert!(f.service.claim_idle_shutdown());
        assert!(Leave::admit(Arc::clone(&f.service)).is_none());
    }

    #[test]
    fn admission_is_bounded_and_released_on_drop() {
        let f = Fixture::new();
        let mut guards: Vec<_> = (0..MAX_CONNECTIONS)
            .map(|_| Leave::admit(Arc::clone(&f.service)).unwrap())
            .collect();
        assert!(Leave::admit(Arc::clone(&f.service)).is_none());
        drop(guards.pop());
        assert!(Leave::admit(Arc::clone(&f.service)).is_some());
        drop(guards);
        assert_eq!(f.service.active.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn file_selection_filters_query_and_actual_directory() {
        let f = Fixture::new();
        let mut r = f.request(Operation::Select);
        r.path = Some("example.txt".into());
        r.mode = Some("grep".into());
        r.query = Some("AKIAIOSFODNN7EXAMPLE".into());
        f.service.file_search.select(&r);
        let count = || {
            f.service
                .lock()
                .db
                .query_row("SELECT count(*) FROM file_selections", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap()
        };
        assert_eq!(count(), 0);
        std::fs::write(f.home.join("config.toml"), r#"{"cwdFilter":[".*"]}"#).unwrap();
        r.query = Some("ordinary".into());
        f.service.file_search.select(&r);
        assert_eq!(count(), 0);
        std::fs::write(f.home.join("config.toml"), r#"{"cwdFilter":["/private$"]}"#).unwrap();
        r.cwd = Some(format!("{}/private", r.directory.as_deref().unwrap()));
        r.scope = Some(true);
        assert!(f.service.file_search.select(&r).ok);
        assert_eq!(count(), 0);
        r.cwd = None; // Older clients still filter the search directory.
        assert!(f.service.file_search.select(&r).ok);
        assert_eq!(count(), 1);
    }

    /// One record with a fake program on PATH: the background sync indexes its tldr examples.
    #[test]
    fn record_syncs_examples_for_a_new_program_on_path() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let platform = smcli_search::tldr::current_platform();
        let sources = smcli_search::commands::bundled_sources().expect("bundled tldr data");
        let refs = smcli_search::commands::source_refs(&sources);
        // Pre-existing index with one program, so discovery adds incrementally instead of waiting for a full build.
        let index = f.command_index(&refs);
        index
            .add(
                "tar",
                &CommandIndex::gather(&refs, "tar", platform).expect("tar examples"),
            )
            .unwrap();
        // A fake jq executable on the request's PATH.
        let bin = f.home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("jq"), "").unwrap();
        std::fs::set_permissions(bin.join("jq"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            CommandIndex::gather(&refs, "jq", platform).is_some(),
            "test needs jq pages in the bundled tldr"
        );
        let mut r = f.request(Operation::Record);
        r.event = Some("12345678-89ab-4cde-8012-3456789abcde".into());
        r.command = Some("jq . file.json".into());
        r.shell = Some("zsh".into());
        r.session = Some("test".into());
        r.exit_code = Some(0);
        smcli_core::caller::CallerContext::from_env(&HashMap::from([
            ("HOME".into(), f.home.to_string_lossy().into_owned()),
            ("PATH".into(), bin.to_string_lossy().into_owned()),
        ]))
        .apply(&mut r);
        f.service.record(f.as_record(&r)).unwrap();
        // The sync thread finishes: jq examples land in the index (what bare `@@` reads).
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            {
                let sync = f.service.command_sync.lock().unwrap();
                if sync.known.contains("jq")
                    && sync.checked.contains_key(bin.to_string_lossy().as_ref())
                {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "sync did not index jq");
            std::thread::sleep(Duration::from_millis(50));
        }
        let examples = index.examples("jq").unwrap().expect("jq examples indexed");
        assert!(!examples.is_empty());
        assert!(examples.iter().all(|example| example.source == "tldr"));
    }

    /// A capture whose PATH lacks indexed programs keeps them: one shell's PATH must not wipe the index.
    #[test]
    fn record_sync_keeps_examples_missing_from_a_capture_path() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let platform = smcli_search::tldr::current_platform();
        let sources = smcli_search::commands::bundled_sources().expect("bundled tldr data");
        let refs = smcli_search::commands::source_refs(&sources);
        let index = f.command_index(&refs);
        index
            .add(
                "tar",
                &CommandIndex::gather(&refs, "tar", platform).expect("tar examples"),
            )
            .unwrap();
        let bin = f.home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("jq"), "").unwrap();
        std::fs::set_permissions(bin.join("jq"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let record = |event: &str, path: &str| {
            let mut r = f.request(Operation::Record);
            r.event = Some(event.into());
            r.command = Some("jq . file.json".into());
            r.shell = Some("zsh".into());
            r.session = Some("test".into());
            r.exit_code = Some(0);
            r.shell_path = Some(path.into());
            f.service.record(f.as_record(&r)).unwrap();
        };
        let bin_path = bin.to_string_lossy().into_owned();
        record("42345678-89ab-4cde-8012-3456789abcde", &bin_path);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if f.service.command_sync.lock().unwrap().known.contains("jq") {
                break;
            }
            assert!(Instant::now() < deadline, "sync did not index jq");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(index.examples("jq").unwrap().is_some());
        // Uninstall: the exe is gone. A record with a different PATH re-triggers the sync.
        std::fs::remove_file(bin.join("jq")).unwrap();
        record(
            "52345678-89ab-4cde-8012-3456789abcde",
            &format!("{bin_path}:"),
        );
        // Poll only the sync state: the index file is single-open, so reading it here would
        // race the sync thread's open and fail the sync.
        let changed = format!("{bin_path}:");
        loop {
            if f.service
                .command_sync
                .lock()
                .unwrap()
                .checked
                .contains_key(&changed)
            {
                break;
            }
            assert!(Instant::now() < deadline, "sync did not run");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            index.examples("jq").unwrap().is_some() && index.examples("tar").unwrap().is_some()
        );
    }

    /// Waits for a finished sync that looked `program` up on `path`.
    fn wait_checked(f: &Fixture, path: &str, program: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            {
                let sync = f.service.command_sync.lock().unwrap();
                if !sync.running
                    && sync
                        .checked
                        .get(path)
                        .is_some_and(|set| set.contains(program))
                {
                    return;
                }
            }
            assert!(Instant::now() < deadline, "sync did not finish");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn record_on_path(f: &Fixture, event: &str, command: &str, path: &str) {
        let mut r = f.request(Operation::Record);
        r.event = Some(event.into());
        r.command = Some(command.into());
        r.shell = Some("zsh".into());
        r.session = Some("test".into());
        r.exit_code = Some(0);
        r.shell_path = Some(path.into());
        f.service.record(f.as_record(&r)).unwrap();
    }

    fn seeded_index_with_jq_bin(f: &Fixture) -> String {
        use std::os::unix::fs::PermissionsExt;
        let platform = smcli_search::tldr::current_platform();
        let sources = smcli_search::commands::bundled_sources().expect("bundled tldr data");
        let refs = smcli_search::commands::source_refs(&sources);
        let index = f.command_index(&refs);
        index
            .add(
                "tar",
                &CommandIndex::gather(&refs, "tar", platform).expect("tar examples"),
            )
            .unwrap();
        let bin = f.home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        std::fs::write(bin.join("jq"), "").unwrap();
        std::fs::set_permissions(bin.join("jq"), std::fs::Permissions::from_mode(0o755)).unwrap();
        bin.to_string_lossy().into_owned()
    }

    /// Two shells with different PATHs each sync once, then neither re-syncs the other.
    #[test]
    fn alternating_paths_sync_once_each() {
        let f = Fixture::new();
        let a = seeded_index_with_jq_bin(&f);
        let b = format!("{a}:");
        record_on_path(&f, "62345678-89ab-4cde-8012-3456789abcde", "jq . x", &a);
        wait_checked(&f, &a, "jq");
        record_on_path(&f, "72345678-89ab-4cde-8012-3456789abcde", "jq . y", &b);
        wait_checked(&f, &b, "jq");
        f.service.command_sync.lock().unwrap().known.clear();
        record_on_path(&f, "82345678-89ab-4cde-8012-3456789abcde", "jq . z", &a);
        record_on_path(&f, "92345678-89ab-4cde-8012-3456789abcde", "jq . w", &b);
        std::thread::sleep(Duration::from_millis(500));
        // A re-sync would have refilled known.
        assert!(f.service.command_sync.lock().unwrap().known.is_empty());
    }

    /// A program missed on one PATH is still discovered on another PATH that has it.
    #[test]
    fn program_known_elsewhere_syncs_on_new_path() {
        let f = Fixture::new();
        let a = seeded_index_with_jq_bin(&f);
        let b = String::from("/nonexistent-smcli-path");
        record_on_path(&f, "a2345678-89ab-4cde-8012-3456789abcde", "tar --help", &a);
        wait_checked(&f, &a, "tar");
        record_on_path(&f, "b2345678-89ab-4cde-8012-3456789abcde", "jq . x", &b);
        wait_checked(&f, &b, "jq");
        assert!(f.service.command_sync.lock().unwrap().absent.contains("jq"));
        record_on_path(&f, "c2345678-89ab-4cde-8012-3456789abcde", "jq . y", &a);
        wait_checked(&f, &a, "jq");
        assert!(!f.service.command_sync.lock().unwrap().absent.contains("jq"));
    }

    /// History programs absent from PATH are remembered after a sync too.
    #[test]
    fn sync_remembers_history_programs() {
        assert_eq!(
            recorded_program("FOO=1 make", None).as_deref(),
            Some("make")
        );
        assert_eq!(
            recorded_program("alias", Some("FOO=1 make")).as_deref(),
            Some("make")
        );
        let f = Fixture::new();
        let platform = smcli_search::tldr::current_platform();
        let sources = smcli_search::commands::bundled_sources().expect("bundled tldr data");
        let refs = smcli_search::commands::source_refs(&sources);
        let index = f.command_index(&refs);
        index
            .add(
                "tar",
                &CommandIndex::gather(&refs, "tar", platform).expect("tar examples"),
            )
            .unwrap();
        assert!(CommandIndex::gather(&refs, "zzz-smcli-noexamples", platform).is_none());
        let bin = f.home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        // Deliberately absent from PATH: shell functions and local scripts need no executable here.
        let record = |event: &str| {
            let mut r = f.request(Operation::Record);
            r.event = Some(event.into());
            r.command = Some("zzz-smcli-noexamples --flag".into());
            r.shell = Some("zsh".into());
            r.session = Some("test".into());
            r.exit_code = Some(0);
            r.shell_path = Some(bin.to_string_lossy().into_owned());
            f.service.record(f.as_record(&r)).unwrap();
        };
        record("22345678-89ab-4cde-8012-3456789abcde");
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if f.service
                .command_sync
                .lock()
                .unwrap()
                .known
                .contains("zzz-smcli-noexamples")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "sync did not remember the empty program"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(index.examples("zzz-smcli-noexamples").unwrap().is_none());
        // A completed rescan replaces known, so it would remove this sentinel.
        f.service
            .command_sync
            .lock()
            .unwrap()
            .known
            .insert("__no_rescan_sentinel".into());
        record("32345678-89ab-4cde-8012-3456789abcde");
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            f.service
                .command_sync
                .lock()
                .unwrap()
                .known
                .contains("__no_rescan_sentinel")
        );
    }

    #[test]
    fn sync_remembers_history_programs_retries_newly_installed() {
        use std::os::unix::fs::PermissionsExt;
        let f = Fixture::new();
        let platform = smcli_search::tldr::current_platform();
        let sources = smcli_search::commands::bundled_sources().expect("bundled tldr data");
        let refs = smcli_search::commands::source_refs(&sources);
        let index = f.command_index(&refs);
        index
            .add(
                "tar",
                &CommandIndex::gather(&refs, "tar", platform).expect("tar examples"),
            )
            .unwrap();
        let bin = f.home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let path = bin.to_string_lossy().into_owned();
        let record = |event: &str| {
            let mut r = f.request(Operation::Record);
            r.event = Some(event.into());
            r.command = Some("jq . file.json".into());
            r.shell = Some("zsh".into());
            r.session = Some("test".into());
            r.exit_code = Some(0);
            r.shell_path = Some(path.clone());
            f.service.record(f.as_record(&r)).unwrap();
        };
        let wait_for_sync = || {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let sync = f.service.command_sync.lock().unwrap();
                if !sync.running && sync.known.contains("jq") {
                    break;
                }
                drop(sync);
                assert!(Instant::now() < deadline, "sync did not finish");
                std::thread::sleep(Duration::from_millis(50));
            }
        };
        record("62345678-89ab-4cde-8012-3456789abcde");
        wait_for_sync();
        assert!(f.service.command_sync.lock().unwrap().absent.contains("jq"));
        assert!(index.examples("jq").unwrap().is_none());
        // An unresolved program must return before attempting to spawn a sync.
        f.service
            .command_sync
            .lock()
            .unwrap()
            .known
            .insert("__no_rescan_sentinel".into());
        record("72345678-89ab-4cde-8012-3456789abcde");
        assert!(!f.service.command_sync.lock().unwrap().running);
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            f.service
                .command_sync
                .lock()
                .unwrap()
                .known
                .contains("__no_rescan_sentinel")
        );
        std::fs::write(bin.join("jq"), "").unwrap();
        std::fs::set_permissions(bin.join("jq"), std::fs::Permissions::from_mode(0o755)).unwrap();
        record("82345678-89ab-4cde-8012-3456789abcde");
        wait_for_sync();
        assert!(!f.service.command_sync.lock().unwrap().absent.contains("jq"));
        assert!(index.examples("jq").unwrap().is_some());
    }

    #[test]
    fn record_during_suggestion_evidence_is_not_blocked() {
        let f = Fixture::new();
        let context = RankingContext::default();
        let (snapshot, _) = f.service.suggestion_snapshot("", &context, false).unwrap();
        let (entered, started) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let (done, recorded) = std::sync::mpsc::channel();
        let directory = f.home.to_string_lossy().into_owned();
        let completed = std::thread::scope(|scope| {
            scope.spawn(move || {
                let slow = |commands: &[String]| {
                    entered.send(()).unwrap();
                    wait.recv().unwrap();
                    vec![false; commands.len()]
                };
                snapshot.suggestions_with_evidence(
                    &directory,
                    "",
                    10,
                    now(),
                    Some(&context),
                    Some(&slow),
                    None,
                    None,
                );
            });
            started.recv_timeout(Duration::from_secs(2)).unwrap();
            scope.spawn(|| {
                f.record();
                done.send(()).unwrap();
            });
            let completed = recorded.recv_timeout(Duration::from_secs(2)).is_ok();
            release.send(()).unwrap();
            completed
        });
        assert!(completed, "record waited for suggestion evidence");
    }

    #[test]
    fn record_during_corpus_build_prevents_stale_publication() {
        let f = Fixture::new();
        let r = f.request(Operation::Search);
        let directory = r.directory.as_deref().unwrap();
        f.service
            .build_corpus(&f.as_caller(&r), directory, None, None, || f.record())
            .unwrap();
        assert!(f.service.lock().corpus.is_none());
        let (entries, _, _) = f
            .service
            .current_corpus(&f.as_caller(&r), directory, None, None)
            .unwrap();
        assert!(entries.contains_key("echo concurrent"));
    }

    #[test]
    fn equal_length_native_rewrite_invalidates_corpus() {
        let f = Fixture::new();
        let path = f.home.join(".zsh_history");
        std::fs::write(&path, "echo before\n").unwrap();
        let first = std::fs::metadata(&path).unwrap().modified().unwrap();
        let mut r = f.request(Operation::Search);
        r.histfile = Some(path.to_string_lossy().into_owned());
        r.login_shell = Some("/bin/zsh".into());
        let directory = r.directory.as_deref().unwrap();
        f.service
            .current_corpus(&f.as_caller(&r), directory, None, None)
            .unwrap();
        std::fs::write(&path, "echo after!\n").unwrap();
        let seconds = first
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let nanos = (first
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
            + 1)
            % 1_000_000_000;
        let modified = std::time::UNIX_EPOCH + Duration::new(seconds, nanos);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let (entries, _, _) = f
            .service
            .current_corpus(&f.as_caller(&r), directory, None, None)
            .unwrap();
        assert!(entries.contains_key("echo after!"));
        assert!(!entries.contains_key("echo before"));
    }

    #[test]
    fn capture_filter_edit_keeps_engine() {
        let f = Fixture::new();
        f.search();
        let old = f.service.lock().engine.as_ref().unwrap().1.clone();
        std::fs::write(
            f.home.join("config.toml"),
            "{\"historyFilter\":[\"secret\"]}",
        )
        .unwrap();
        f.search();
        let current = f
            .service
            .load_engine(&f.config_path(&f.request(Operation::Search)), || {
                panic!("unnecessary reload")
            })
            .unwrap();
        assert!(Arc::ptr_eq(&old, &current));
    }

    #[test]
    fn model_file_change_reloads_engine() {
        let f = Fixture::new();
        let model = f.copy_model("model");
        f.use_model(&model);
        f.search();
        let old = Arc::downgrade(&f.service.lock().engine.as_ref().unwrap().1);
        let identity = f.service.lock().engine.as_ref().unwrap().0.clone();
        let sources = smcli_search::commands::bundled_sources().unwrap();
        let refs = smcli_search::commands::source_refs(&sources);
        let index = f.command_index(&refs);
        let old_index = Arc::downgrade(&index);
        drop(index);
        let tokenizer = model.join("tokenizer.json");
        let mut text = std::fs::read_to_string(&tokenizer).unwrap();
        text.push('\n');
        std::fs::write(&tokenizer, text).unwrap();
        f.search();
        assert!(old.upgrade().is_none());
        assert!(old_index.upgrade().is_none());
        assert_ne!(f.service.lock().engine.as_ref().unwrap().0, identity);
    }

    #[test]
    fn same_content_new_path_keeps_engine() {
        let f = Fixture::new();
        f.search();
        let old = f.service.lock().engine.as_ref().unwrap().1.clone();
        let model = f.copy_model("same-model");
        f.use_model(&model);
        f.search();
        assert!(Arc::ptr_eq(
            &old,
            &f.service.lock().engine.as_ref().unwrap().1
        ));
    }

    #[test]
    fn same_length_rewrite_with_restored_mtime_reloads() {
        let f = Fixture::new();
        let model = f.copy_model("model");
        f.use_model(&model);
        f.search();
        let old = Arc::downgrade(&f.service.lock().engine.as_ref().unwrap().1);
        let identity = f.service.lock().engine.as_ref().unwrap().0.clone();
        let sources = smcli_search::commands::bundled_sources().unwrap();
        let refs = smcli_search::commands::source_refs(&sources);
        let index = f.command_index(&refs);
        let old_index = Arc::downgrade(&index);
        drop(index);
        let files = Potion::model_files(Some(&model)).unwrap();
        let before = FileStats::read(&files).unwrap();
        let tokenizer = model.join("tokenizer.json");
        let modified = std::fs::metadata(&tokenizer).unwrap().modified().unwrap();
        let text = std::fs::read_to_string(&tokenizer).unwrap();
        let changed = text.replace("\"max_length\":8192", "\"max_length\":8193");
        assert_ne!(changed, text);
        assert_eq!(changed.len(), text.len());
        std::thread::sleep(Duration::from_millis(10));
        std::fs::write(&tokenizer, changed).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&tokenizer)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();
        let after = FileStats::read(&files).unwrap();
        assert_eq!(before.0[1].2, after.0[1].2);
        assert_eq!((before.0[1].3, before.0[1].4), (after.0[1].3, after.0[1].4));
        assert_ne!(before, after);
        f.search();
        assert!(old.upgrade().is_none());
        assert!(old_index.upgrade().is_none());
        assert_ne!(f.service.lock().engine.as_ref().unwrap().0, identity);
        let mut r = f.request(Operation::Embed);
        r.query = Some("list files".into());
        let response = f.service.dispatch(&r);
        assert!(response.ok, "{response:?}");
        let model = smcli_search::configured_model(
            &f.home,
            &HashMap::from([(
                "SMCLI_CONFIG".into(),
                f.home.join("config.toml").to_string_lossy().into_owned(),
            )]),
        )
        .unwrap();
        let reader = CommandIndex::reader(
            smcli_search::setup::index_directory(&f.service.history),
            model,
            &refs,
        );
        assert_eq!(response.model, Some(reader.index_name()));
    }

    #[test]
    fn model_changed_during_load_is_not_cached() {
        let f = Fixture::new();
        let model = f.copy_model("model");
        f.use_model(&model);
        f.service
            .load_engine(&f.config_path(&f.request(Operation::Search)), || {
                let tokenizer = model.join("tokenizer.json");
                let mut text = std::fs::read_to_string(&tokenizer).unwrap();
                text.push('\n');
                std::fs::write(tokenizer, text).unwrap();
            })
            .unwrap();
        assert!(f.service.lock().engine.is_none());
        f.search();
        assert!(f.service.lock().engine.is_some());
    }

    #[test]
    fn engine_reload_does_not_hold_state_lock() {
        let f = Fixture::new();
        let r = f.request(Operation::Search);
        f.service
            .load_engine(&f.config_path(&r), || {
                assert!(f.service.state.try_lock().is_ok());
                f.record();
            })
            .unwrap();
        assert!(f.service.lock().engine.is_some());
    }

    #[test]
    fn engine_reload_drops_old_model_first() {
        let f = Fixture::new();
        let r = f.request(Operation::Search);
        let old = f.service.current_engine(&f.config_path(&r)).unwrap();
        f.service.lock().engine.as_mut().unwrap().0.identity = "stale".into();
        f.service
            .load_engine(&f.config_path(&r), || {
                assert!(f.service.lock().engine.is_none())
            })
            .unwrap();
        assert!(!Arc::ptr_eq(
            &old,
            &f.service.lock().engine.as_ref().unwrap().1
        ));
    }

    #[test]
    fn pick_keeps_outside_write_visible() {
        let f = Fixture::new();
        std::fs::write(f.home.join("config.toml"), "{}").unwrap();
        let other = f.service.history.open_connection().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            other
                .execute_batch("CREATE TABLE outside_write (x); COMMIT")
                .unwrap();
        });
        rx.recv().unwrap();
        // refresh reads the version before the outside commit; record_pick then waits for it.
        let response = f.service.select_command(
            "cargo test".into(),
            None,
            f.home.to_string_lossy().into_owned(),
            "suggest".into(),
            "test".into(),
            f.home.join("config.toml"),
        );
        writer.join().unwrap();
        assert!(response.ok, "{response:?}");
        // Re-reading the version after record_pick would swallow the outside commit.
        let mut state = f.service.lock();
        assert_ne!(state.data_version, data_version(&state.db).unwrap());
        Service::refresh(&mut state).unwrap();
        assert_eq!(state.data_version, data_version(&state.db).unwrap());
    }

    #[test]
    fn suggest_includes_project_test_candidates() {
        let f = Fixture::new();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(
            project.path().join("Cargo.toml"),
            "[package]\nname = \"testproj\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::create_dir(project.path().join("src")).unwrap();
        std::fs::write(
            project.path().join("src/lib.rs"),
            "#[test]\nfn my_test() {}\n",
        )
        .unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .arg(project.path())
                .status()
                .unwrap()
                .success()
        );
        let mut warm = f.request(Operation::Files);
        warm.directory = Some(project.path().to_string_lossy().into_owned());
        warm.query = Some("".into());
        assert!(f.service.file_search.files(&warm).ok);
        let root = FileSearch::root(project.path().to_str().unwrap()).unwrap();
        let test_candidates =
            crate::test_candidates::test_candidates(&f.service.file_search, &root, None);
        assert!(
            test_candidates
                .iter()
                .any(|c| c.command == "cargo test my_test"),
            "{test_candidates:?}"
        );
        let mut r = f.request(Operation::Suggest);
        r.directory = Some(project.path().to_string_lossy().into_owned());
        r.prefix = Some("cargo test".into());
        let response = f
            .service
            .ranked(f.as_ranked(&r).0, f.as_ranked(&r).1)
            .unwrap();
        let suggestions: Vec<_> = response.suggestions.unwrap();
        let test = suggestions
            .iter()
            .find(|s| s.command == "cargo test my_test")
            .expect("{suggestions:?}");
        assert!(
            test.why
                .as_ref()
                .unwrap()
                .iter()
                .any(|w| w == "project test"),
            "{test:?}"
        );
        let mut off = f.request(Operation::Suggest);
        off.directory = Some(project.path().to_string_lossy().into_owned());
        off.prefix = Some("cargo test".into());
        off.ranking_off = Some("tests".into());
        let response = f
            .service
            .ranked(f.as_ranked(&off).0, f.as_ranked(&off).1)
            .unwrap();
        let suggestions: Vec<_> = response.suggestions.unwrap();
        assert!(
            !suggestions
                .iter()
                .any(|s| s.command == "cargo test my_test"),
            "{suggestions:?}"
        );
    }
}

struct Leave(Arc<Service>);

impl Leave {
    fn admit(service: Arc<Service>) -> Option<Self> {
        service
            .active
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < MAX_CONNECTIONS).then_some(n + 1)
            })
            .ok()?;
        Some(Self(service))
    }
}

impl Drop for Leave {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

/// SIGTERM, SIGINT and SIGHUP remove the socket while it is still ours and exit. The handler only calls
/// async-signal-safe functions (stat, unlink, _exit) on data fixed before it is installed.
mod signals {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::sync::OnceLock;

    static SOCKET: OnceLock<(CString, u64)> = OnceLock::new();

    extern "C" fn stop(_: libc::c_int) {
        if let Some((path, inode)) = SOCKET.get() {
            // SAFETY: stat and unlink are async-signal-safe; `path` is a valid C string that lives forever.
            unsafe {
                let mut info: libc::stat = std::mem::zeroed();
                if libc::stat(path.as_ptr(), &mut info) == 0 && info.st_ino as u64 == *inode {
                    libc::unlink(path.as_ptr());
                }
            }
        }
        // SAFETY: _exit is async-signal-safe.
        unsafe { libc::_exit(0) }
    }

    pub fn install(socket: &Path, inode: Option<u64>) {
        if let (Ok(path), Some(inode)) = (CString::new(socket.as_os_str().as_bytes()), inode) {
            let _ = SOCKET.set((path, inode));
        }
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            // SAFETY: `stop` has the signature signal(3) expects.
            unsafe {
                libc::signal(
                    signal,
                    stop as extern "C" fn(libc::c_int) as libc::sighandler_t,
                )
            };
        }
    }
}
