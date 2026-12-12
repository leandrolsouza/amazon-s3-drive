use crate::config_parser::{parse_s3_endpoint, s3_endpoint_error};
use crate::conflict_resolver::ConflictResolver;
use crate::db::Database;
use crate::file_watcher::FileWatcher;
use crate::language::tr;
use crate::models::{
    AppConfig, ConflictEvent, ConflictInfo, ExtensionStat, FileEntry, FileStatusEvent, GlobalSyncState,
    InitialCompleteEvent, LocalFsEvent, ObjectDetailedMetadata, S3Error, S3ObjectVersion,
    StorageAnalytics, SyncError, SyncErrorEvent, SyncOperation, SyncOperationType, SyncState,
    TransferProgressEvent,
};
use crate::network_detector::NetworkDetector;
use crate::queue_manager::QueueManager;
use crate::s3_client::{
    compute_md5, ensure_dir_exists, transfer_temp_file, S3Client, UploadGuard, TRANSFER_TEMP_PREFIX,
};
use crate::status_monitor::StatusMonitor;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex, RwLock,
};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

#[path = "deletion_review.rs"]
mod deletion_review;
mod mass_review;
pub use mass_review::MassReview;
mod reconciliation;
mod trash;
use reconciliation::SyncDirection;

pub trait EventEmitter: Send + Sync {
    fn emit_json(&self, event: &str, payload: serde_json::Value);
}

#[derive(Default, Clone)]
pub struct RecordingEmitter {
    pub events: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
}

impl EventEmitter for RecordingEmitter {
    fn emit_json(&self, event: &str, payload: serde_json::Value) {
        self.events
            .lock()
            .unwrap()
            .push((event.to_string(), payload));
    }
}

pub struct TauriEmitter {
    pub app_handle: tauri::AppHandle,
}

impl EventEmitter for TauriEmitter {
    fn emit_json(&self, event: &str, payload: serde_json::Value) {
        use tauri::Emitter;
        let _ = self.app_handle.emit(event, payload);
    }
}

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_attempts: u32,
    pub base_delay_ms: u64,
    pub backoff_factor: f64,
    pub jitter_range_ms: u64,
    pub download_fixed_delay_ms: u64,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay_ms: 1_000,
            backoff_factor: 2.0,
            jitter_range_ms: 500,
            download_fixed_delay_ms: 10_000,
        }
    }
}

impl RetryPolicy {
    pub fn fast_for_tests() -> Self {
        Self {
            max_attempts: 3,
            base_delay_ms: 5,
            backoff_factor: 2.0,
            jitter_range_ms: 2,
            download_fixed_delay_ms: 5,
        }
    }

    pub fn delay_for_attempt(&self, attempt: u32, is_download: bool) -> Duration {
        if is_download {
            Duration::from_millis(self.download_fixed_delay_ms)
        } else {
            let exp = (self.base_delay_ms as f64)
                * self.backoff_factor.powi(attempt.saturating_sub(1) as i32);
            Duration::from_millis(exp as u64)
        }
    }
}

/// Substitui "/" pelo separador do SO (Requisito 1.4)
pub fn s3_key_to_local_path(key: &str, base: &Path) -> PathBuf {
    let normalized = normalize_key(key);
    let mut result = base.to_path_buf();
    for part in normalized.split('/').filter(|s| !s.is_empty()) {
        result.push(part);
    }
    result
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        return metadata.file_attributes() & 0x400 != 0;
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn path_within_sync_folder(path: &Path, base: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(base) else {
        return false;
    };
    if !relative
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
        || !fs::symlink_metadata(base).is_ok_and(|meta| meta.is_dir() && !is_link(&meta))
    {
        return false;
    }
    let mut current = base.to_path_buf();
    for part in relative.components() {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if is_link(&metadata) => return false,
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return false,
        }
    }
    true
}

fn require_local_path(path: &Path, base: &Path) -> Result<(), SyncError> {
    if path_within_sync_folder(path, base) {
        Ok(())
    } else {
        Err(SyncError::Io(
            tr(
                "The path is outside the sync folder or redirects elsewhere.",
                "Caminho fora da pasta de sincronização ou com redirecionamento.",
            )
            .into(),
        ))
    }
}

fn scoped_key<'a>(key: &'a str, cfg: &AppConfig) -> Result<&'a str, SyncError> {
    let prefix = cfg.s3_prefix.as_deref().unwrap_or("").trim_matches('/');
    let relative = if prefix.is_empty() {
        Some(key)
    } else {
        key.strip_prefix(prefix)
            .and_then(|suffix| suffix.strip_prefix('/'))
    };
    relative.filter(|key| !key.is_empty()).ok_or_else(|| {
        SyncError::Config(
            tr(
                "The S3 key must be within the sync prefix.",
                "A chave S3 deve pertencer ao prefixo de sincronização.",
            )
            .into(),
        )
    })
}

fn internal_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == deletion_review::TRASH || name.starts_with(TRANSFER_TEMP_PREFIX)
}

fn safe_relative_path(relative: &str, base: &Path) -> Result<PathBuf, SyncError> {
    let mut path = base.to_path_buf();
    for part in relative.strip_suffix('/').unwrap_or(relative).split('/') {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.contains(['\\', '\0'])
            || internal_name(part)
            || (cfg!(windows)
                && (part.contains([':', '<', '>', '"', '|', '?', '*'])
                    || part.ends_with(['.', ' '])
                    || windows_device_name(part)))
        {
            return Err(SyncError::Io(
                tr(
                    "Invalid key or local path.",
                    "Chave ou caminho local inválido.",
                )
                .into(),
            ));
        }
        path.push(part);
    }
    Ok(path)
}

fn windows_device_name(part: &str) -> bool {
    let stem = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

/// Substitui separador do SO por "/" e normaliza separadores consecutivos (Requisito 1.4)
pub fn local_path_to_s3_key(path: &Path, base: &Path) -> String {
    let relative = path.strip_prefix(base).unwrap_or(path);
    let components: Vec<String> = relative
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(os_str) => Some(os_str.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();
    normalize_key(&components.join("/"))
}

pub fn normalize_key(key: &str) -> String {
    key.replace('\\', "/")
        .split('/')
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .collect::<Vec<_>>()
        .join("/")
}

/// Aplica o prefixo S3 configurado a uma chave relativa.
/// Centraliza a conversão em todos os tipos de operação local (upload, exclusão e renomeação),
/// garantindo que nenhum evento produza uma chave sem o prefixo correto.
pub fn apply_s3_prefix(key: String, prefix: &Option<String>) -> String {
    if let Some(ref p) = prefix {
        let clean = p.trim_matches('/');
        if !clean.is_empty() {
            return format!("{}/{}", clean, key);
        }
    }
    key
}

/// Gera um identificador de identidade de sincronização a partir dos campos que definem
/// o destino e a origem dos arquivos. Usado para detectar troca de configuração entre sessões.
pub fn config_fingerprint(config: &AppConfig) -> String {
    let scope = format!(
        "{}|{}|{}|{}|{}",
        config.bucket_name.trim(),
        config.local_path.trim(),
        config.s3_prefix.as_deref().unwrap_or("").trim_matches('/'),
        config.aws_region.trim(),
        config
            .endpoint_url
            .as_deref()
            .unwrap_or("")
            .trim_matches('/')
    );
    match config.connection_id.as_deref().filter(|id| *id != "legacy") {
        Some(id) => format!("{scope}|connection:{id}"),
        None => scope,
    }
}

/// Verifica se o arquivo corresponde a algum padrão glob de exclusão (Requisito 9.3, 9.4, 9.8)
pub fn is_excluded(path: &Path, patterns: &[String]) -> bool {
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_else(|| path.to_str().unwrap_or(""));

    if file_name.is_empty() {
        return false;
    }

    patterns.iter().any(|p| {
        glob::Pattern::new(p)
            .map(|pat| pat.matches(file_name))
            .unwrap_or(false)
    })
}

struct SyncWorker {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    sync_now: Arc<Notify>,
}

struct PendingConflict {
    key: String,
    copy: String,
    etag: String,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Debug)]
pub enum Verification {
    #[default]
    Waiting,
    Checking,
    Verified,
    Failed,
}

#[derive(Default)]
struct CheckStatus {
    phase: Verification,
    last_success: Option<DateTime<Utc>>,
}

#[derive(Serialize)]
pub struct SyncHealth {
    pub mass_review: Option<MassReview>,
    pub running: bool,
    pub state: GlobalSyncState,
    pub verification: Verification,
    pub last_success: Option<DateTime<Utc>>,
    pub needs_review: bool,
    pub has_failed_operations: bool,
    pub queue: crate::models::QueueStats,
}

pub struct SyncEngine {
    config: Arc<RwLock<AppConfig>>,
    s3_client: Arc<RwLock<Option<S3Client>>>,
    db: Database,
    queue_manager: Arc<QueueManager>,
    status_monitor: Arc<StatusMonitor>,
    network_detector: NetworkDetector,
    emitter: Arc<dyn EventEmitter>,
    running: Arc<AtomicBool>,
    initial_sync_done: Arc<AtomicBool>,
    active_transfers: Arc<AtomicUsize>,
    retry_policy: RetryPolicy,
    watcher: Arc<Mutex<Option<FileWatcher>>>,
    reconciliation_lock: tokio::sync::Mutex<()>,
    batch_lock: tokio::sync::Mutex<()>,
    worker: tokio::sync::Mutex<Option<SyncWorker>>,
    stopping: AtomicBool,
    pending_conflicts: Mutex<HashMap<String, PendingConflict>>,
    check: Arc<Mutex<CheckStatus>>,
    rescan_needed: AtomicBool,
}

impl SyncEngine {
    pub fn new(
        config: AppConfig,
        s3_client: Option<S3Client>,
        db: Database,
        queue_manager: Arc<QueueManager>,
        status_monitor: Arc<StatusMonitor>,
        network_detector: NetworkDetector,
        emitter: Arc<dyn EventEmitter>,
    ) -> Self {
        Self {
            config: Arc::new(RwLock::new(config)),
            s3_client: Arc::new(RwLock::new(s3_client)),
            db,
            queue_manager,
            status_monitor,
            network_detector,
            emitter,
            running: Arc::new(AtomicBool::new(false)),
            initial_sync_done: Arc::new(AtomicBool::new(false)),
            active_transfers: Arc::new(AtomicUsize::new(0)),
            retry_policy: RetryPolicy::default(),
            watcher: Arc::new(Mutex::new(None)),
            reconciliation_lock: tokio::sync::Mutex::new(()),
            batch_lock: tokio::sync::Mutex::new(()),
            worker: tokio::sync::Mutex::new(None),
            stopping: AtomicBool::new(false),
            pending_conflicts: Mutex::new(HashMap::new()),
            check: Arc::default(),
            rescan_needed: AtomicBool::new(false),
        }
    }

    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    pub fn set_s3_client(&self, client: S3Client) {
        *self.s3_client.write().unwrap() = Some(client);
    }

    pub(crate) fn invalidate_s3_client(&self) {
        *self.s3_client.write().unwrap() = None;
    }

    pub fn reload_config(&self, new_config: AppConfig) {
        let mut config = self.config.write().unwrap();
        let identity_changed = config_fingerprint(&config) != config_fingerprint(&new_config);
        if identity_changed {
            *self.s3_client.write().unwrap() = None;
            *self.check.lock().unwrap() = CheckStatus::default();
        }
        *config = new_config;
        drop(config);
        if identity_changed {
            // A identidade de sincronização mudou: descartar dados obsoletos do banco e
            // do monitor de estado para evitar que operações antigas afetem o novo destino.
            if let Err(e) = self.db.clear_all_sync_data() {
                eprintln!("Aviso: falha ao limpar dados de sincronização obsoletos: {e}");
            }
            self.status_monitor.clear_all();
            self.pending_conflicts.lock().unwrap().clear();
        }
    }

    pub fn get_config(&self) -> AppConfig {
        self.config.read().unwrap().clone()
    }

    pub(crate) fn configured_s3(&self) -> Result<(AppConfig, S3Client), SyncError> {
        let config = self.config.read().unwrap();
        let client = self.s3_client.read().unwrap().clone().ok_or_else(|| {
            SyncError::Credentials(
                tr(
                    "The S3 client has not been initialized. Start sync first.",
                    "Cliente S3 não inicializado. Inicie a sincronização primeiro.",
                )
                .into(),
            )
        })?;
        Ok((config.clone(), client))
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn health(&self) -> SyncHealth {
        let running = self.is_running();
        let (verification, last_success) = {
            let check = self.check.lock().unwrap();
            (check.phase, check.last_success)
        };
        let queue_state = self
            .db
            .connection()
            .lock()
            .unwrap()
            .query_row(
                "SELECT (SELECT COUNT(*) FROM sync_queue WHERE state='Pending'),
                 EXISTS(SELECT 1 FROM sync_queue WHERE state='Processing'),
                 EXISTS(SELECT 1 FROM sync_queue WHERE state='Failed'),
                 EXISTS(SELECT 1 FROM deletion_reviews)",
                [],
                |row| {
                    Ok((
                        row.get::<_, usize>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            );
        let queue_unavailable = queue_state.is_err();
        let (pending_count, processing, failed, review) = queue_state.unwrap_or_default();
        let mass_review = self.mass_review();
        let invalid_review = mass_review.is_err();
        let mass_review = mass_review.unwrap_or_default();
        let needs_review =
            mass_review.is_some() || review || !self.pending_conflicts.lock().unwrap().is_empty();
        let files = self.status_monitor.global_state();
        let state = if !self.network_detector.is_online() || files == GlobalSyncState::Offline {
            GlobalSyncState::Offline
        } else if queue_unavailable || invalid_review
            || verification == Verification::Failed
            || failed
            || files == GlobalSyncState::Error
        {
            GlobalSyncState::Error
        } else if !running
            || verification != Verification::Verified
            || needs_review
            || processing
            || pending_count > 0
            || self.active_transfers.load(Ordering::SeqCst) > 0
        {
            GlobalSyncState::Syncing
        } else {
            files
        };
        SyncHealth {
            mass_review,
            running,
            state,
            verification,
            last_success,
            needs_review,
            has_failed_operations: failed,
            queue: crate::models::QueueStats {
                pending_count,
                is_full: pending_count >= crate::queue_manager::QUEUE_MAX_SIZE,
            },
        }
    }

    fn report_check(&self, phase: Verification) {
        let mut check = self.check.lock().unwrap();
        check.phase = phase;
        if phase == Verification::Verified {
            check.last_success = Some(Utc::now());
        }
        drop(check);
        self.emit_void("sync:health-changed");
    }

    pub fn status_monitor(&self) -> Arc<StatusMonitor> {
        Arc::clone(&self.status_monitor)
    }

    pub fn last_file_sync_time(&self) -> Result<Option<String>, rusqlite::Error> {
        let fingerprint = config_fingerprint(&self.get_config());
        if self.db.get_config_fingerprint()?.as_deref() != Some(fingerprint.as_str()) {
            return Ok(None);
        }
        self.db.last_file_sync_time()
    }

    pub fn queue_manager(&self) -> Arc<QueueManager> {
        Arc::clone(&self.queue_manager)
    }

    pub fn active_transfers_count(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.active_transfers)
    }

    fn emit<T: Serialize>(&self, event: &str, payload: &T) {
        if let Ok(val) = serde_json::to_value(payload) {
            self.emitter.emit_json(event, val);
        }
    }

    fn emit_void(&self, event: &str) {
        self.emitter.emit_json(event, serde_json::Value::Null);
    }

    pub async fn start(self: &Arc<Self>) -> Result<(), SyncError> {
        let mut worker = self.worker.lock().await;
        if worker.is_some() {
            return Ok(());
        }
        let cfg = self.get_config();
        if cfg.local_path.trim().is_empty() {
            return Err(SyncError::Config(
                tr(
                    "The local folder path is not configured.",
                    "Caminho da pasta local não configurado.",
                )
                .to_string(),
            ));
        }

        let endpoint = parse_s3_endpoint(cfg.endpoint_url.as_deref())
            .map_err(|_| SyncError::Config(s3_endpoint_error().into()))?;
        let local_dir = PathBuf::from(&cfg.local_path);
        if self.db.get_config_fingerprint().ok().flatten().as_deref()
            == Some(config_fingerprint(&cfg).as_str())
            && !self
                .db
                .list_file_entries()
                .map_err(|e| SyncError::Queue(e.to_string()))?
                .is_empty()
        {
            fs::read_dir(&local_dir).map_err(|_| SyncError::Io(
                tr("The synced folder is unavailable. Reconnect the drive or restore the folder before syncing.", "A pasta sincronizada está indisponível. Reconecte o disco ou restaure a pasta antes de sincronizar.").into()
            ))?;
        }
        // Requisito 1.1 e 1.6: criar Pasta_Local se não existir; falhar se inválida/inacessível
        fs::create_dir_all(&local_dir).map_err(|e| {
            SyncError::Io(crate::language::localized_format!(
                "Could not create or access local folder '{}': {}",
                "Não foi possível criar ou acessar a pasta local '{}': {}",
                local_dir.display(),
                e
            ))
        })?;

        require_local_path(&local_dir, &local_dir)?;

        // Requisito 1.7 e 4.6: testar acesso ao bucket antes de iniciar
        let client_opt = self.s3_client.read().unwrap().clone();
        if let Some(client) = &client_opt {
            client
                .test_prefix_access(cfg.s3_prefix.as_deref())
                .await
                .map_err(|e| {
                    self.emit_void("credentials:invalid");
                    SyncError::Credentials(crate::language::localized_format!(
                        "Could not access S3 bucket '{}': {}",
                        "Falha ao acessar o bucket S3 '{}': {}",
                        cfg.bucket_name,
                        e
                    ))
                })?;
            self.network_detector.set_online(true);
        } else {
            return Err(SyncError::Credentials(
                tr(
                    "The S3 client or credentials are not configured.",
                    "Cliente S3 / credenciais não configurados.",
                )
                .to_string(),
            ));
        }

        // Verificar se a identidade de configuração mudou desde a última sessão.
        // Se mudou, descartar dados obsoletos antes de iniciar a sincronização
        // (cobre o cenário de cold-start com banco de dados de uma sessão anterior).
        let current_fp = config_fingerprint(&cfg);
        let stored_fp = self.db.get_config_fingerprint().ok().flatten();
        if stored_fp.as_deref() != Some(current_fp.as_str()) {
            let _ = self.db.clear_all_sync_data();
            let _ = self.db.set_config_fingerprint(&current_fp);
            self.status_monitor.clear_all();
            self.pending_conflicts.lock().unwrap().clear();
        }

        self.report_check(Verification::Waiting);
        self.rescan_needed.store(false, Ordering::SeqCst);
        self.initial_sync_done.store(false, Ordering::SeqCst);

        // Configurar callback de conectividade para emitir eventos e drenar fila ao reconectar (Requisito 8.3)
        let emitter = Arc::clone(&self.emitter);
        let reconnected = Arc::new(tokio::sync::Notify::new());
        let reconnect_signal = Arc::clone(&reconnected);
        let check = Arc::clone(&self.check);
        self.network_detector.on_state_change(move |online| {
            check.lock().unwrap().phase = Verification::Waiting;
            if online {
                emitter.emit_json("network:online", serde_json::Value::Null);
                reconnect_signal.notify_one();
            } else {
                emitter.emit_json("network:offline", serde_json::Value::Null);
            }
        });

        // Iniciar loop de detecção de conectividade em background (Requisito 8.1)
        let probe_address = endpoint
            .and_then(|url| {
                Some(format!(
                    "{}:{}",
                    url.host_str()?,
                    url.port_or_known_default()?
                ))
            })
            .unwrap_or_else(|| "s3.amazonaws.com:443".into());
        if client_opt.as_ref().is_some_and(S3Client::uses_network) {
            self.network_detector.start(&probe_address);
        }

        // Iniciar FileWatcher
        let (fs_tx, mut fs_rx) = mpsc::channel::<LocalFsEvent>(256);
        let mut fw = FileWatcher::new(local_dir, fs_tx)?;
        fw.start()?;
        *self.watcher.lock().unwrap() = Some(fw);

        // Recuperar operações interrompidas por crash ou fechamento forçado (Requisito 8.6)
        self.queue_manager.recover_interrupted_items()?;

        // Primeira varredura inicial: remota + local (Requisito 1.2, 10.1)
        self.poll_remote_changes().await?;
        self.process_queue().await?;
        if self.mass_review()?.is_none() {
            self.scan_local_directory().await?;
            self.process_queue().await?;
        } else {
            self.rescan_needed.store(true, Ordering::SeqCst);
        }
        self.running.store(true, Ordering::SeqCst);
        self.emit_void("sync:health-changed");

        let engine = Arc::clone(self);
        let cancel = CancellationToken::new();
        let shutdown = cancel.clone();
        let sync_now = Arc::new(Notify::new());
        let manual_check = Arc::clone(&sync_now);
        let task = tokio::spawn(async move {
            let next_poll = || {
                let seconds = engine.get_config().sync_interval_secs.clamp(1, 60);
                tokio::time::sleep(Duration::from_secs(seconds))
            };
            let poll = next_poll();
            tokio::pin!(poll);
            let mut flush_at = None;
            let mut check_deletions = false;
            loop {
                let poll_remote = tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => break,
                    _ = reconnected.notified() => {
                        if engine.queue_manager.requeue_failed_items().is_err() {
                            engine.report_check(Verification::Failed);
                        }
                        true
                    }
                    _ = manual_check.notified() => true,
                    _ = &mut poll => true,
                    _ = tokio::time::sleep_until(flush_at.unwrap_or_else(tokio::time::Instant::now)), if flush_at.is_some() => {
                        flush_at = None;
                        std::mem::take(&mut check_deletions)
                    }
                    event = fs_rx.recv() => {
                        let Some(event) = event else { break; };
                        flush_at.get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_secs(2));
                        if matches!(&event, LocalFsEvent::Deleted(_))
                            && matches!(SyncDirection::from_config(&engine.get_config()), SyncDirection::Bidirectional) {
                            check_deletions = true;
                            continue;
                        }
                        let _guard = if matches!(&event, LocalFsEvent::Deleted(_)) {
                            None
                        } else {
                            Some(engine.reconciliation_lock.lock().await)
                        };
                        if engine.process_local_event(event).await.is_err() {
                            engine.rescan_needed.store(true, Ordering::SeqCst);
                            engine.report_check(Verification::Failed);
                        }
                        continue;
                    }
                };
                if poll_remote {
                    if engine.network_detector.is_online() {
                        if engine.poll_remote_changes().await.is_err() {
                            engine.status_monitor.log_error("SyncEngine", tr(
                                "Sync check failed.", "Falha na verificação da sincronização.",
                            ));
                        }
                    }
                    poll.set(next_poll());
                }
                if flush_at.is_none() && engine.process_queue().await.is_err() {
                    engine.report_check(Verification::Failed);
                }
            }
            engine.running.store(false, Ordering::SeqCst);
            engine.emit_void("sync:health-changed");
        });
        *worker = Some(SyncWorker {
            cancel,
            task,
            sync_now,
        });

        Ok(())
    }

    pub async fn request_remote_sync(&self) -> Result<(), String> {
        let worker = self.worker.lock().await;
        let worker = worker
            .as_ref()
            .filter(|worker| !worker.task.is_finished())
            .ok_or_else(|| {
                tr(
                    "Start synchronization before requesting a check.",
                    "Inicie a sincronização antes de solicitar uma verificação.",
                )
                .to_string()
            })?;
        if !self.network_detector.is_online() {
            return Err(tr(
                "The app is offline. Try again when it reconnects.",
                "O app está offline. Tente novamente quando a conexão voltar.",
            )
            .to_string());
        }
        worker.sync_now.notify_one();
        Ok(())
    }

    /// Para o watcher e encerra o ciclo atual antes de permitir um novo início.
    pub async fn stop(&self) -> Result<(), SyncError> {
        let mut worker = self.worker.lock().await;
        self.stopping.store(true, Ordering::SeqCst);
        self.running.store(false, Ordering::SeqCst);
        self.report_check(Verification::Waiting);
        if let Some(worker) = worker.as_ref() {
            worker.cancel.cancel();
        }
        self.network_detector.stop();
        self.network_detector.clear_callbacks();

        if let Some(mut fw) = self.watcher.lock().unwrap().take() {
            fw.stop();
        }

        if let Some(worker) = worker.as_mut() {
            let _ = (&mut worker.task).await;
        }
        *worker = None;
        // Inclui lotes iniciados por comandos manuais fora da tarefa do watcher.
        let _batch = self.batch_lock.lock().await;
        self.drain_active_transfers().await;
        self.stopping.store(false, Ordering::SeqCst);
        Ok(())
    }

    pub async fn drain_active_transfers(&self) {
        while self.active_transfers.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn enqueue_and_notify(&self, op: SyncOperation) -> Result<Option<i64>, SyncError> {
        match self.queue_manager.enqueue(op.clone())? {
            Some(id) => {
                self.status_monitor
                    .set_state(&op.s3_key, SyncState::Pending);
                self.emit(
                    "sync:file-status-changed",
                    &FileStatusEvent {
                        path: op.s3_key,
                        state: SyncState::Pending,
                    },
                );
                Ok(Some(id))
            }
            None => {
                self.emit_void("queue:full");
                Err(SyncError::QueueFull)
            }
        }
    }

    pub async fn process_local_event(&self, event: LocalFsEvent) -> Result<(), SyncError> {
        let cfg = self.get_config();
        if cfg.sync_direction.eq_ignore_ascii_case("DownloadOnly") {
            return Ok(());
        }
        let base = PathBuf::from(&cfg.local_path);

        // Movimentos internos para a pasta de recuperação também disparam eventos do watcher.
        let paths: Vec<&Path> = match &event {
            LocalFsEvent::Created(p) | LocalFsEvent::Modified(p) | LocalFsEvent::Deleted(p) => {
                vec![p]
            }
            LocalFsEvent::Renamed { from, to } => vec![from, to],
        };
        if paths.iter().any(|path| {
            !path_within_sync_folder(path, &base)
                || path
                    .strip_prefix(&base)
                    .map(|relative| {
                        relative
                            .components()
                            .any(|part| internal_name(&part.as_os_str().to_string_lossy()))
                    })
                    .unwrap_or(true)
        }) {
            return Ok(());
        }

        match event {
            LocalFsEvent::Created(path) | LocalFsEvent::Modified(path) => {
                if path.is_dir() || is_excluded(&path, &cfg.exclusion_patterns) {
                    return Ok(());
                }
                // Ignorar arquivos temporários de download ou cópias de conflito geradas
                if path.extension().and_then(|e| e.to_str()) == Some("tmp") {
                    return Ok(());
                }

                let s3_key = apply_s3_prefix(local_path_to_s3_key(&path, &base), &cfg.s3_prefix);

                if self.has_deletion_review(&s3_key)? {
                    return Ok(());
                }

                // Se o arquivo local já está registrado e o hash não mudou desde o último sync,
                // ignorar o evento (ex: arquivo recém-baixado do S3 que disparou evento de FS).
                // Usa local_hash em vez de last_sync_etag para ser correto com uploads multipart
                // e objetos SSE-KMS, onde o ETag remoto nunca coincide com o MD5 local.
                if let Ok(Some(entry)) = self.db.get_file_entry_by_key(&s3_key) {
                    if let Ok(local_md5) = compute_md5(&path) {
                        let reference = entry
                            .local_hash
                            .as_deref()
                            .or(entry.last_sync_etag.as_deref());
                        if reference
                            .map(|h| local_md5.eq_ignore_ascii_case(h))
                            .unwrap_or(false)
                        {
                            return Ok(());
                        }
                    }
                }

                let op = SyncOperation {
                    operation_type: SyncOperationType::Upload,
                    s3_key,
                    local_path: path.to_string_lossy().to_string(),
                    extra: None,
                };
                self.enqueue_and_notify(op)?;
            }
            LocalFsEvent::Deleted(path) => {
                if is_excluded(&path, &cfg.exclusion_patterns) {
                    return Ok(());
                }
                if cfg.sync_direction.eq_ignore_ascii_case("UploadOnly") {
                    let _guard = self.reconciliation_lock.lock().await;
                    fs::read_dir(&base).map_err(|e| SyncError::Io(e.to_string()))?;
                    let entries = self
                        .db
                        .list_file_entries()
                        .map_err(|e| SyncError::Queue(e.to_string()))?;
                    for entry in entries {
                        let local = Path::new(&entry.local_path);
                        if !local.starts_with(&path)
                            || scoped_key(&entry.s3_key, &cfg)
                                .and_then(|key| safe_relative_path(key, &base))
                                .is_err()
                            || !path_within_sync_folder(local, &base)
                            || is_excluded(local, &cfg.exclusion_patterns)
                            || local
                                .try_exists()
                                .map_err(|err| SyncError::Io(err.to_string()))?
                        {
                            continue;
                        }
                        self.enqueue_and_notify(SyncOperation {
                            operation_type: SyncOperationType::Delete,
                            s3_key: entry.s3_key,
                            local_path: entry.local_path,
                            extra: entry.last_sync_etag,
                        })?;
                    }
                } else {
                    self.poll_remote_changes().await?;
                }
            }
            LocalFsEvent::Renamed { from, to } => {
                if is_excluded(&to, &cfg.exclusion_patterns) {
                    return Ok(());
                }
                let from_key = apply_s3_prefix(local_path_to_s3_key(&from, &base), &cfg.s3_prefix);
                let to_key = apply_s3_prefix(local_path_to_s3_key(&to, &base), &cfg.s3_prefix);
                if self.has_deletion_review(&from_key)? || self.has_deletion_review(&to_key)? {
                    return Ok(());
                }
                let op = SyncOperation {
                    operation_type: SyncOperationType::Rename,
                    s3_key: from_key,
                    local_path: to.to_string_lossy().to_string(),
                    extra: Some(to_key),
                };
                self.enqueue_and_notify(op)?;
            }
        }

        Ok(())
    }

    pub async fn poll_remote_changes(&self) -> Result<(), SyncError> {
        let _guard = self.reconciliation_lock.lock().await;
        if !self.network_detector.is_online() {
            self.report_check(Verification::Waiting);
            return Ok(());
        }
        self.report_check(Verification::Checking);
        let result = async {
            let _batch = self.batch_lock.lock().await;
            if self.mass_review()?.is_some() {
                return Ok(());
            }
            self.reconcile_remote(None).await?;
            if self.rescan_needed.load(Ordering::SeqCst) && self.mass_review()?.is_none() {
                self.scan_local_directory().await?;
                self.rescan_needed.store(false, Ordering::SeqCst);
            }
            Ok(())
        }
        .await;
        self.report_check(
            if !self.network_detector.is_online() || self.mass_review()?.is_some() {
                Verification::Waiting
            } else if result.is_ok() {
                Verification::Verified
            } else {
                Verification::Failed
            },
        );
        result
    }

    async fn reconcile_remote(&self, approval: Option<&str>) -> Result<(), SyncError> {
        let (cfg, s3_client) = self.configured_s3()?;
        let direction = SyncDirection::from_config(&cfg);
        let is_upload_only = direction.is_upload_only();
        let base = PathBuf::from(&cfg.local_path);
        fs::read_dir(&base).map_err(|e| SyncError::Io(e.to_string()))?;
        if !cfg.sync_direction.eq_ignore_ascii_case("Bidirectional") {
            for review in self
                .deletion_reviews()?
                .into_iter()
                .filter(|review| !review.queued)
            {
                self.clear_deletion_review(&review.s3_key)?;
            }
        }

        let remote_objects = match s3_client.list_objects(cfg.s3_prefix.as_deref()).await {
            Ok(objs) => objs,
            Err(S3Error::Auth(msg)) => {
                self.emit_void("credentials:expired");
                return Err(SyncError::Credentials(msg));
            }
            Err(e) => return Err(SyncError::from(e)),
        };

        // Indexar entradas existentes por s3_key para buscas O(1) no loop abaixo.
        let existing_entries: HashMap<String, FileEntry> = self
            .db
            .list_file_entries()
            .map_err(|e| SyncError::Queue(e.to_string()))?
            .into_iter()
            .map(|e| (e.s3_key.clone(), e))
            .collect();

        let queued_reviews: HashMap<_, _> = self
            .deletion_reviews()?
            .into_iter()
            .filter(|review| review.queued)
            .map(|review| (review.s3_key.clone(), review))
            .collect();
        let active_deletes = self.queue_manager.active_delete_keys()?;
        if self.guard_scan(&cfg, &existing_entries, &remote_objects, &active_deletes, approval)? {
            return Ok(());
        }
        let mut seen_keys = HashSet::new();

        for s3_obj in &remote_objects {
            let Ok(relative_key) = scoped_key(&s3_obj.key, &cfg) else {
                continue;
            };
            seen_keys.insert(s3_obj.key.clone());
            if active_deletes.contains(&s3_obj.key) {
                continue;
            }
            let Ok(mapped_path) = safe_relative_path(relative_key, &base) else {
                continue;
            };
            // Entradas antigas podem referir-se a um caminho sincronizado diferente.
            let previous = existing_entries.get(&s3_obj.key);
            let local_path = previous
                .filter(|_| !s3_obj.key.ends_with('/'))
                .map(|entry| PathBuf::from(&entry.local_path))
                .unwrap_or(mapped_path);
            if !path_within_sync_folder(&local_path, &base)
                || is_excluded(&local_path, &cfg.exclusion_patterns)
            {
                continue;
            }
            if let Some(review) = queued_reviews.get(&s3_obj.key) {
                let mut entry = existing_entries
                    .get(&s3_obj.key)
                    .cloned()
                    .unwrap_or_else(|| Self::delete_review_entry(&s3_obj.key, &review.local_path));
                entry.local_path = review.local_path.clone();
                if path_within_sync_folder(Path::new(&entry.local_path), &base) {
                    self.review_queued_deletion(&entry, s3_obj)?;
                }
                continue;
            }
            if s3_obj.key.ends_with('/') {
                if !is_upload_only {
                    self.reconcile_folder_marker(direction, &local_path, previous, s3_obj)?;
                }
                continue;
            }
            self.reconcile_file(
                &cfg,
                &s3_client,
                &s3_obj.key,
                &local_path,
                existing_entries.get(&s3_obj.key),
                Some(s3_obj),
            )
            .await?;
        }

        for key in queued_reviews
            .keys()
            .filter(|key| !seen_keys.contains(*key))
        {
            self.clear_deletion_review(key)?;
        }

        // Objetos que existiam no file_registry mas foram removidos do S3 (Requisito 3.3)
        if !is_upload_only {
            for (s3_key, entry) in &existing_entries {
                if !seen_keys.contains(s3_key)
                    && !active_deletes.contains(s3_key)
                    && scoped_key(s3_key, &cfg).is_ok()
                {
                    let local_path = PathBuf::from(&entry.local_path);
                    if !path_within_sync_folder(&local_path, &base)
                        || is_excluded(&local_path, &cfg.exclusion_patterns)
                    {
                        continue;
                    }
                    if s3_key.ends_with('/') {
                        self.clear_deletion_review(s3_key)?;
                        self.finish_queued_delete(s3_key)?;
                        self.status_monitor.remove_state(s3_key);
                    } else {
                        self.reconcile_file(
                            &cfg,
                            &s3_client,
                            s3_key,
                            &local_path,
                            Some(entry),
                            None,
                        )
                        .await?;
                    }
                }
            }
        }

        Ok(())
    }

    pub async fn process_queue(self: &Arc<Self>) -> Result<(), SyncError> {
        let _batch = self.batch_lock.lock().await;
        if self.mass_review()?.is_some() {
            return Ok(());
        }
        self.drain_checked_queue(None).await
    }

    async fn drain_checked_queue(
        self: &Arc<Self>,
        approval: Option<&str>,
    ) -> Result<(), SyncError> {
        if !self.network_detector.is_online() {
            return Ok(());
        }

        let (cfg, s3_client) = self.configured_s3()?;
        let base = PathBuf::from(&cfg.local_path);
        let Some(last_id) = self.guard_queue(&cfg, approval)? else {
            return Ok(());
        };
        let concurrency = cfg.max_concurrent_transfers.clamp(1, 16);
        let synced_in_batch = Arc::new(AtomicUsize::new(0));

        loop {
            if self.stopping.load(Ordering::SeqCst) || !self.network_detector.is_online() {
                break;
            }

            let mut batch = Vec::with_capacity(concurrency);
            for _ in 0..concurrency {
                match self.queue_manager.dequeue_until(last_id)? {
                    Some(item) => batch.push(item),
                    None => break,
                }
            }

            if batch.is_empty() {
                break;
            }

            let mut handles = Vec::with_capacity(batch.len());
            for item in batch {
                let engine = Arc::clone(self);
                let client = s3_client.clone();
                let base_dir = base.clone();
                let synced_counter = Arc::clone(&synced_in_batch);

                handles.push(tokio::spawn(async move {
                    engine.active_transfers.fetch_add(1, Ordering::SeqCst);
                    let s3_key = item.operation.s3_key.clone();

                    engine.status_monitor.set_state(&s3_key, SyncState::Syncing);
                    engine.emit(
                        "sync:file-status-changed",
                        &FileStatusEvent {
                            path: s3_key.clone(),
                            state: SyncState::Syncing,
                        },
                    );

                    let is_download =
                        matches!(item.operation.operation_type, SyncOperationType::Download);
                    let mut last_error = String::new();
                    let mut succeeded = false;

                    for attempt in 1..=engine.retry_policy.max_attempts {
                        let exec_res = engine
                            .execute_single_operation(&item.operation, &client, &base_dir)
                            .await;

                        match exec_res {
                            Ok(()) => {
                                succeeded = true;
                                break;
                            }
                            Err(SyncError::Credentials(msg)) => {
                                engine.emit_void("credentials:expired");
                                last_error = msg;
                                break;
                            }
                            Err(e) => {
                                last_error = e.to_string();
                                if attempt < engine.retry_policy.max_attempts {
                                    let delay =
                                        engine.retry_policy.delay_for_attempt(attempt, is_download);
                                    tokio::time::sleep(delay).await;
                                }
                            }
                        }
                    }

                    if succeeded {
                        let _ = engine.queue_manager.mark_completed(item.id);
                        let state = if engine.has_deletion_review(&s3_key).unwrap_or(false)
                            || engine
                                .pending_conflicts
                                .lock()
                                .unwrap()
                                .contains_key(&item.operation.local_path)
                        {
                            SyncState::Pending
                        } else {
                            SyncState::Synced
                        };
                        engine.status_monitor.set_state(&s3_key, state.clone());
                        engine.emit(
                            "sync:file-status-changed",
                            &FileStatusEvent {
                                path: s3_key,
                                state: state.clone(),
                            },
                        );
                        if state == SyncState::Synced {
                            synced_counter.fetch_add(1, Ordering::SeqCst);
                        }
                    } else {
                        let _ = engine.queue_manager.mark_failed(item.id, &last_error);
                        engine
                            .status_monitor
                            .set_state(&s3_key, SyncState::Error(last_error.clone()));
                        engine.emit(
                            "sync:file-status-changed",
                            &FileStatusEvent {
                                path: s3_key.clone(),
                                state: SyncState::Error(last_error.clone()),
                            },
                        );
                        engine.emit(
                            "sync:error",
                            &SyncErrorEvent {
                                file: s3_key,
                                error: last_error,
                                retry_count: engine.retry_policy.max_attempts,
                            },
                        );
                    }

                    engine.active_transfers.fetch_sub(1, Ordering::SeqCst);
                }));
            }

            for h in handles {
                h.await.map_err(|e| SyncError::Queue(e.to_string()))?;
            }
        }

        if !self.initial_sync_done.swap(true, Ordering::SeqCst) {
            self.emit(
                "sync:initial-complete",
                &InitialCompleteEvent {
                    files_synced: synced_in_batch.load(Ordering::SeqCst),
                },
            );
        }

        Ok(())
    }

    fn record_transfer_usage(&self, config: &AppConfig, upload: bool, bytes: u64) {
        if self
            .db
            .record_transfer(&crate::costs::transfer_scope(config), upload, bytes)
            .is_err()
        {
            eprintln!("Could not persist local transfer usage");
        }
    }

    async fn execute_single_operation(
        &self,
        op: &SyncOperation,
        s3_client: &S3Client,
        base: &Path,
    ) -> Result<(), SyncError> {
        let cfg = self.get_config();
        safe_relative_path(scoped_key(&op.s3_key, &cfg)?, base)?;
        if !path_within_sync_folder(Path::new(&op.local_path), base) {
            return Err(SyncError::Io(
                tr(
                    "The path is outside the sync folder.",
                    "Caminho fora da pasta de sincronização.",
                )
                .into(),
            ));
        }
        if op.extra.as_deref() != Some("deletion-review") && self.has_deletion_review(&op.s3_key)? {
            return Err(SyncError::Conflict(
                tr(
                    "Deletion is awaiting review.",
                    "Exclusão aguardando sua decisão.",
                )
                .into(),
            ));
        }
        // Uma operação recuperada pode ser anterior ao conflito da varredura inicial.
        if matches!(
            op.operation_type,
            SyncOperationType::Upload | SyncOperationType::Download
        ) && self
            .pending_conflicts
            .lock()
            .unwrap()
            .contains_key(&op.local_path)
        {
            return Ok(());
        }
        match op.operation_type {
            SyncOperationType::Upload => {
                let path = PathBuf::from(&op.local_path);
                if !path.exists() {
                    return Ok(());
                }

                let previous = self
                    .db
                    .get_file_entry_by_key(&op.s3_key)
                    .map_err(|e| SyncError::Queue(e.to_string()))?;
                let restoring = op.extra.as_deref() == Some("deletion-review");
                let expected = previous
                    .as_ref()
                    .and_then(|entry| entry.last_sync_etag.as_deref());
                let meta = fs::metadata(&path).map_err(|e| SyncError::Io(e.to_string()))?;
                let file_size = meta.len();
                let multipart = S3Client::requires_multipart(file_size);
                let upload_only = SyncDirection::from_config(&cfg).is_upload_only();
                // Evitar enviar todas as partes quando já há divergência. A condição
                // na gravação continua obrigatória mesmo depois deste HEAD.
                let observed = if !restoring && (multipart || (upload_only && expected.is_some())) {
                    Some(match s3_client.head_object(&op.s3_key).await {
                        Ok(remote) => Some(remote.etag),
                        Err(S3Error::ObjectNotFound) => None,
                        Err(err) => return Err(err.into()),
                    })
                } else {
                    None
                };
                let expected = if upload_only && observed == Some(None) {
                    None
                } else {
                    expected
                };
                let condition = if restoring {
                    UploadGuard::Restore
                } else {
                    UploadGuard::Sync(expected)
                };

                self.emit(
                    "sync:transfer-progress",
                    &TransferProgressEvent {
                        path: op.s3_key.clone(),
                        operation: SyncOperationType::Upload,
                        bytes_transferred: 0,
                        total_bytes: file_size,
                        percent: 0,
                    },
                );

                let result = if observed
                    .as_ref()
                    .is_some_and(|etag| etag.as_deref() != expected)
                {
                    Err(S3Error::PreconditionFailed)
                } else if multipart {
                    let resume = if restoring {
                        None
                    } else {
                        self.db.get_multipart_state(&op.s3_key).ok().flatten()
                    };
                    let key_for_ev = op.s3_key.clone();
                    s3_client
                        .upload_parts(
                            &op.s3_key,
                            &path,
                            resume,
                            |sent, total| {
                                let pct = if total > 0 {
                                    ((sent.saturating_mul(100)) / total).min(100) as u8
                                } else {
                                    100
                                };
                                self.emit(
                                    "sync:transfer-progress",
                                    &TransferProgressEvent {
                                        path: key_for_ev.clone(),
                                        operation: SyncOperationType::Upload,
                                        bytes_transferred: sent,
                                        total_bytes: total,
                                        percent: pct,
                                    },
                                );
                            },
                            condition,
                        )
                        .await
                } else {
                    s3_client.put_file(&op.s3_key, &path, condition).await
                };
                let (etag, hash) = match result {
                    Ok(uploaded) => {
                        self.record_transfer_usage(&cfg, true, file_size);
                        uploaded
                    }
                    Err(S3Error::PreconditionFailed) if !restoring => {
                        let hash = compute_md5(&path)?;
                        let remote = match s3_client.head_object(&op.s3_key).await {
                            Ok(remote) => remote,
                            Err(S3Error::ObjectNotFound)
                                if expected.is_some()
                                    && matches!(
                                        SyncDirection::from_config(&cfg),
                                        SyncDirection::Bidirectional
                                    ) =>
                            {
                                if let Some(entry) = &previous {
                                    self.save_deletion_review(
                                        entry,
                                        None,
                                        Some(hash),
                                        false,
                                        true,
                                    )?;
                                }
                                return Ok(());
                            }
                            Err(err) => return Err(err.into()),
                        };
                        if remote.etag != hash {
                            let entry = FileEntry {
                                size_bytes: file_size,
                                local_modified_time: meta
                                    .modified()
                                    .ok()
                                    .map(DateTime::<Utc>::from),
                                ..Self::delete_review_entry(&op.s3_key, &op.local_path)
                            };
                            let info = ConflictResolver::new(base.to_owned())
                                .resolve(&entry, &remote, s3_client)
                                .await?;
                            self.record_conflict(&op.s3_key, &remote.etag, &info);
                            return Ok(());
                        }
                        (remote.etag, hash)
                    }
                    Err(err) => return Err(err.into()),
                };
                if !multipart {
                    self.emit(
                        "sync:transfer-progress",
                        &TransferProgressEvent {
                            path: op.s3_key.clone(),
                            operation: SyncOperationType::Upload,
                            bytes_transferred: file_size,
                            total_bytes: file_size,
                            percent: 100,
                        },
                    );
                }
                let local_hash = Some(hash);
                let now = Utc::now();
                let entry = FileEntry {
                    s3_key: op.s3_key.clone(),
                    local_path: op.local_path.clone(),
                    sync_state: SyncState::Synced,
                    last_sync_etag: Some(etag),
                    local_hash,
                    last_sync_time: Some(now),
                    local_modified_time: Some(now),
                    size_bytes: file_size,
                };
                self.db
                    .upsert_file_entry(&entry)
                    .map_err(|e| SyncError::Queue(e.to_string()))?;
                self.status_monitor
                    .set_file_status(&op.s3_key, SyncState::Synced, file_size);
                Ok(())
            }
            SyncOperationType::Download => {
                let dest = PathBuf::from(&op.local_path);
                if op.s3_key.ends_with('/') {
                    let remote = s3_client.head_object(&op.s3_key).await?;
                    return self.materialize_folder_marker(&dest, &remote);
                }
                self.emit(
                    "sync:transfer-progress",
                    &TransferProgressEvent {
                        path: op.s3_key.clone(),
                        operation: SyncOperationType::Download,
                        bytes_transferred: 0,
                        total_bytes: 0,
                        percent: 15,
                    },
                );
                let (temp, etag, hash) = s3_client.stage_download(&op.s3_key, &dest).await?;
                let size_bytes = temp
                    .as_file()
                    .metadata()
                    .map_err(|e| SyncError::Io(e.to_string()))?
                    .len();
                self.record_transfer_usage(&cfg, false, size_bytes);
                require_local_path(&dest, base)?;
                let previous = self
                    .db
                    .get_file_entry_by_key(&op.s3_key)
                    .map_err(|e| SyncError::Queue(e.to_string()))?;
                let restoring = op.extra.as_deref() == Some("deletion-review");
                let exists = dest
                    .try_exists()
                    .map_err(|e| SyncError::Io(e.to_string()))?;
                if exists {
                    let current = compute_md5(&dest)?;
                    let reference = previous.as_ref().and_then(|entry| {
                        entry
                            .local_hash
                            .as_deref()
                            .or(entry.last_sync_etag.as_deref())
                    });
                    if current != hash && (restoring || reference != Some(current.as_str())) {
                        let remote = s3_client.head_object(&op.s3_key).await?;
                        let metadata =
                            fs::metadata(&dest).map_err(|e| SyncError::Io(e.to_string()))?;
                        let entry = FileEntry {
                            size_bytes: metadata.len(),
                            local_modified_time: metadata
                                .modified()
                                .ok()
                                .map(DateTime::<Utc>::from),
                            ..Self::delete_review_entry(&op.s3_key, &op.local_path)
                        };
                        let info =
                            ConflictResolver::preserve_download(&entry, &remote, temp, &etag)?;
                        self.record_conflict(&op.s3_key, &etag, &info);
                        return Ok(());
                    }
                    if current != hash {
                        temp.persist(&dest)
                            .map_err(|e| SyncError::Io(e.to_string()))?;
                    }
                } else {
                    if !restoring
                        && matches!(
                            SyncDirection::from_config(&cfg),
                            SyncDirection::Bidirectional
                        )
                    {
                        if let Some(entry) =
                            previous.as_ref().filter(|e| e.last_sync_etag.is_some())
                        {
                            let remote = s3_client.head_object(&op.s3_key).await?;
                            let changed = entry.last_sync_etag.as_deref() != Some(&remote.etag);
                            self.save_deletion_review(entry, Some(&remote), None, false, changed)?;
                            return Ok(());
                        }
                    }
                    temp.persist_noclobber(&dest)
                        .map_err(|e| SyncError::Io(e.to_string()))?;
                }
                self.emit(
                    "sync:transfer-progress",
                    &TransferProgressEvent {
                        path: op.s3_key.clone(),
                        operation: SyncOperationType::Download,
                        bytes_transferred: size_bytes,
                        total_bytes: size_bytes,
                        percent: 100,
                    },
                );
                let local_hash = Some(hash);
                let now = Utc::now();
                let entry = FileEntry {
                    s3_key: op.s3_key.clone(),
                    local_path: op.local_path.clone(),
                    sync_state: SyncState::Synced,
                    last_sync_etag: Some(etag),
                    local_hash,
                    last_sync_time: Some(now),
                    local_modified_time: Some(now),
                    size_bytes,
                };
                self.db
                    .upsert_file_entry(&entry)
                    .map_err(|e| SyncError::Queue(e.to_string()))?;
                self.status_monitor
                    .set_file_status(&op.s3_key, SyncState::Synced, size_bytes);
                Ok(())
            }
            SyncOperationType::Delete => {
                if let Some(etag) = op.extra.as_deref().filter(|etag| !etag.is_empty()) {
                    match self
                        .trash_remote_revision(&cfg, s3_client, &op.s3_key, etag)
                        .await
                    {
                        Ok(()) => return self.finish_queued_delete(&op.s3_key),
                        Err(S3Error::PreconditionFailed | S3Error::ObjectNotFound) => {}
                        Err(err) => return Err(err.into()),
                    }
                }
                match s3_client.head_object(&op.s3_key).await {
                    Ok(remote) => {
                        let entry = Self::delete_review_entry(&op.s3_key, &op.local_path);
                        self.review_queued_deletion(&entry, &remote)
                    }
                    Err(S3Error::ObjectNotFound) => self.finish_queued_delete(&op.s3_key),
                    Err(err) => Err(err.into()),
                }
            }
            SyncOperationType::Rename | SyncOperationType::Move => {
                let dst_key = op.extra.as_deref().ok_or_else(|| {
                    SyncError::Io("Missing destination key for Rename/Move".to_string())
                })?;

                safe_relative_path(scoped_key(dst_key, &cfg)?, base)?;

                // Obter ETag e hash local da origem para propagar ao destino (cópia preserva o mesmo conteúdo)
                let (src_etag, src_local_hash) = self
                    .db
                    .get_file_entry_by_key(&op.s3_key)
                    .ok()
                    .flatten()
                    .map(|e| (e.last_sync_etag, e.local_hash))
                    .unwrap_or((None, None));

                // Copiar para o novo caminho com fallback para upload (Requisito 2.3, 2.4)
                let dst_etag: Option<String> = match s3_client
                    .copy_object(&op.s3_key, dst_key)
                    .await
                {
                    Ok(_) => src_etag,
                    Err(_) => {
                        let path = PathBuf::from(&op.local_path);
                        if path.exists() {
                            // Fallback: fazer upload do arquivo local para o destino
                            let etag = s3_client.upload_if_absent(dst_key, &path).await?;
                            self.record_transfer_usage(
                                &cfg,
                                true,
                                fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
                            );
                            Some(etag)
                        } else {
                            // Nem cópia nem upload possíveis — abortar sem excluir a origem
                            return Err(SyncError::Io(crate::language::localized_format!(
                                    "Could not rename '{}': the S3 copy failed and local file '{}' does not exist", "Falha ao renomear '{}': cópia S3 falhou e arquivo local '{}' não existe",
                                    op.s3_key, op.local_path
                                )));
                        }
                    }
                };

                // Requisito 2.9: excluir a origem somente após destino confirmado
                if let Err(e) = s3_client.delete_object(&op.s3_key).await {
                    return Err(SyncError::S3(crate::language::localized_format!(
                        "Object copied to '{}', but the original '{}' could not be deleted: {}",
                        "Objeto copiado para '{}', mas falha ao excluir original '{}': {}",
                        dst_key,
                        op.s3_key,
                        e
                    )));
                }

                let _ = self.db.delete_file_entry(&op.s3_key);

                // Registrar destino no banco para evitar re-download no próximo poll
                let now = Utc::now();
                let size_bytes = PathBuf::from(&op.local_path)
                    .metadata()
                    .map(|m| m.len())
                    .unwrap_or(0);
                // Recomputar hash local do destino; usar hash da origem como fallback
                let dst_local_hash = compute_md5(&PathBuf::from(&op.local_path))
                    .ok()
                    .or(src_local_hash);
                let new_entry = FileEntry {
                    s3_key: dst_key.to_string(),
                    local_path: op.local_path.clone(),
                    sync_state: SyncState::Synced,
                    last_sync_etag: dst_etag,
                    local_hash: dst_local_hash,
                    last_sync_time: Some(now),
                    local_modified_time: Some(now),
                    size_bytes,
                };
                let _ = self.db.upsert_file_entry(&new_entry);
                Ok(())
            }
        }
    }

    fn finish_queued_delete(&self, key: &str) -> Result<(), SyncError> {
        self.db
            .delete_file_entry(key)
            .map_err(|err| SyncError::Queue(err.to_string()))
    }

    fn delete_review_entry(key: &str, path: &str) -> FileEntry {
        FileEntry {
            s3_key: key.into(),
            local_path: path.into(),
            sync_state: SyncState::Pending,
            last_sync_etag: None,
            local_hash: None,
            last_sync_time: None,
            local_modified_time: None,
            size_bytes: 0,
        }
    }

    fn record_conflict(&self, s3_key: &str, etag: &str, info: &ConflictInfo) {
        self.pending_conflicts.lock().unwrap().insert(
            info.local_path.clone(),
            PendingConflict {
                key: s3_key.into(),
                copy: info.conflict_copy_path.clone(),
                etag: etag.into(),
            },
        );
        self.status_monitor.set_state(s3_key, SyncState::Pending);
        self.emit("conflict:detected", &ConflictEvent::new(s3_key, info));
        self.emit_void("sync:health-changed");
    }

    pub(crate) fn scoped_local_path(
        &self,
        key: &str,
        cfg: &AppConfig,
    ) -> Result<PathBuf, SyncError> {
        let base = Path::new(&cfg.local_path);
        let mapped = safe_relative_path(scoped_key(key, cfg)?, base)?;
        let path = self
            .db
            .get_file_entry_by_key(key)
            .map_err(|err| SyncError::Queue(err.to_string()))?
            .map(|entry| PathBuf::from(entry.local_path))
            .unwrap_or(mapped);
        require_local_path(&path, base)?;
        if path == base {
            return Err(SyncError::Io(
                tr(
                    "The S3 key does not identify a file or subfolder.",
                    "A chave S3 não identifica um arquivo ou subpasta.",
                )
                .into(),
            ));
        }
        Ok(path)
    }

    /// Resolve conflito a partir da escolha do usuário na notificação (Requisito 10.3)
    pub fn resolve_conflict_action(
        &self,
        strategy: &str,
        local_path: &str,
        conflict_path: &str,
    ) -> Result<(), SyncError> {
        let mut pending = self.pending_conflicts.lock().unwrap();
        let recorded = pending
            .get(local_path)
            .filter(|path| path.copy == conflict_path)
            .ok_or_else(|| {
                SyncError::Conflict(
                    tr(
                        "The conflict was not found or is out of date.",
                        "Conflito não encontrado ou desatualizado.",
                    )
                    .into(),
                )
            })?;
        let cfg = self.get_config();
        let base = Path::new(&cfg.local_path);
        let local = Path::new(local_path);
        let copy = Path::new(&recorded.copy);
        require_local_path(local, base)?;
        require_local_path(copy, base)?;
        let remote_hash = compute_md5(copy)?;
        let size = fs::metadata(copy)
            .map_err(|e| SyncError::Io(e.to_string()))?
            .len();
        match strategy {
            "remote" => {
                fs::rename(copy, local).map_err(|err| SyncError::Io(err.to_string()))?;
            }
            "local" | "both" => {}
            _ => {
                return Err(SyncError::Conflict(
                    tr(
                        "Unknown resolution strategy.",
                        "Estratégia de resolução desconhecida.",
                    )
                    .into(),
                ))
            }
        }
        let upload =
            strategy != "remote" && !cfg.sync_direction.eq_ignore_ascii_case("DownloadOnly");
        let now = Utc::now();
        let entry = FileEntry {
            last_sync_etag: Some(recorded.etag.clone()),
            local_hash: Some(remote_hash),
            last_sync_time: Some(now),
            local_modified_time: if upload { None } else { Some(now) },
            size_bytes: size,
            sync_state: if upload {
                SyncState::Pending
            } else {
                SyncState::Synced
            },
            ..Self::delete_review_entry(&recorded.key, local_path)
        };
        self.db
            .upsert_file_entry(&entry)
            .map_err(|e| SyncError::Queue(e.to_string()))?;
        if upload {
            self.enqueue_and_notify(SyncOperation {
                operation_type: SyncOperationType::Upload,
                s3_key: recorded.key.clone(),
                local_path: local_path.into(),
                extra: None,
            })?;
        } else {
            self.status_monitor
                .set_file_status(&recorded.key, SyncState::Synced, size);
        }
        if strategy == "local" {
            fs::remove_file(copy).map_err(|err| SyncError::Io(err.to_string()))?;
        }
        pending.remove(local_path);
        drop(pending);
        self.emit_void("sync:health-changed");
        Ok(())
    }

    /// Varre recursivamente a pasta local para detectar arquivos adicionados/modificados enquanto o app estava fechado
    pub async fn scan_local_directory(&self) -> Result<(), SyncError> {
        let cfg = self.get_config();
        let base = PathBuf::from(&cfg.local_path);
        let mut stack = vec![base.clone()];
        while let Some(dir) = stack.pop() {
            let entries = fs::read_dir(&dir).map_err(|e| SyncError::Io(e.to_string()))?;
            for entry_res in entries {
                let entry = entry_res.map_err(|e| SyncError::Io(e.to_string()))?;
                let path = entry.path();
                if !path_within_sync_folder(&path, &base) {
                    continue;
                }
                if path.is_dir() {
                    if path.file_name().and_then(|n| n.to_str()) != Some(deletion_review::TRASH)
                        && !is_excluded(&path, &cfg.exclusion_patterns)
                    {
                        stack.push(path);
                    }
                } else if path.is_file() {
                    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    if name.contains("(conflito-") || name.ends_with(".tmp") {
                        continue;
                    }
                    Box::pin(self.process_local_event(LocalFsEvent::Modified(path))).await?;
                }
            }
        }
        Ok(())
    }

    /// Reenfileira um arquivo específico (ex: em estado de Erro) e processa a fila
    pub async fn retry_file(self: &Arc<Self>, s3_key: &str) -> Result<(), SyncError> {
        let cfg = self.get_config();
        let local_path = self.scoped_local_path(s3_key, &cfg)?;
        if self.queue_manager.retry_failed(Some(s3_key))? > 0
            || self.queue_manager.has_unfinished_operation(s3_key)?
        {
            return self.process_queue().await;
        }

        let op_type = if local_path.exists() {
            match self.db.get_file_entry_by_key(s3_key) {
                Ok(Some(_)) => SyncOperationType::Upload,
                _ => {
                    // Se o objeto existe no S3 mas não no registro, ou foi criado localmente
                    let s3_client_opt = self.s3_client.read().unwrap().clone();
                    if let Some(client) = s3_client_opt {
                        if client.head_object(s3_key).await.is_ok() {
                            SyncOperationType::Download
                        } else {
                            SyncOperationType::Upload
                        }
                    } else {
                        SyncOperationType::Upload
                    }
                }
            }
        } else {
            SyncOperationType::Download
        };

        let op = SyncOperation {
            operation_type: op_type,
            s3_key: s3_key.to_string(),
            local_path: local_path.to_string_lossy().to_string(),
            extra: None,
        };

        self.enqueue_and_notify(op)?;
        self.process_queue().await
    }

    /// Reenfileira todos os arquivos atualmente em estado de Erro e processa a fila em lote
    pub async fn retry_all_failed(self: &Arc<Self>) -> Result<usize, SyncError> {
        let errored_keys: Vec<String> = self
            .status_monitor
            .get_all()
            .into_iter()
            .filter(|f| matches!(f.state, SyncState::Error(_)))
            .map(|f| f.path)
            .collect();

        let cfg = self.get_config();
        let mut count = self.queue_manager.requeue_failed_items()?;

        for s3_key in errored_keys {
            if self.queue_manager.has_unfinished_operation(&s3_key)? {
                continue;
            }
            let local_path = self.scoped_local_path(&s3_key, &cfg)?;
            let op_type = if local_path.exists() {
                SyncOperationType::Upload
            } else {
                SyncOperationType::Download
            };
            let op = SyncOperation {
                operation_type: op_type,
                s3_key,
                local_path: local_path.to_string_lossy().to_string(),
                extra: None,
            };
            if self.enqueue_and_notify(op)?.is_some() {
                count += 1;
            }
        }

        if count > 0 {
            self.process_queue().await?;
        }
        Ok(count)
    }

    /// Gera um link pré-assinado temporário (Presigned URL) para compartilhamento de um objeto S3
    pub async fn presign_object_url(
        &self,
        s3_key: &str,
        expires_in_secs: u64,
    ) -> Result<String, SyncError> {
        let (cfg, client) = self.configured_s3()?;
        scoped_key(s3_key, &cfg)?;
        client
            .generate_presigned_url(s3_key, expires_in_secs)
            .await
            .map_err(SyncError::from)
    }

    /// Importa arquivos externos (Drag & Drop ou seletor) para dentro da pasta mapeada e enfileira upload imediato
    pub async fn import_external_files(
        self: &Arc<Self>,
        source_paths: &[String],
        target_subfolder: Option<&str>,
    ) -> Result<usize, SyncError> {
        let cfg = self.get_config();
        let base = PathBuf::from(&cfg.local_path);
        if cfg.local_path.trim().is_empty() {
            return Err(SyncError::Config(
                tr(
                    "The local folder is not configured.",
                    "Pasta local não configurada.",
                )
                .to_string(),
            ));
        }

        let target_dir = if let Some(sub) = target_subfolder {
            let trimmed = sub.trim().trim_matches('/');
            if trimmed.is_empty() {
                base.clone()
            } else {
                safe_relative_path(trimmed, &base)?
            }
        } else {
            base.clone()
        };

        ensure_dir_exists(&base)?;
        require_local_path(&target_dir, &base)?;
        ensure_dir_exists(&target_dir)?;

        let mut imported = 0usize;
        for src_str in source_paths {
            let src = PathBuf::from(src_str);
            if !src.exists() || !src.is_file() {
                continue;
            }
            let Some(file_name) = src.file_name() else {
                continue;
            };
            let file_name = file_name.to_str().ok_or_else(|| {
                SyncError::Io(tr("Invalid filename.", "Nome de arquivo inválido.").into())
            })?;
            let dest = safe_relative_path(file_name, &target_dir)?;
            require_local_path(&dest, &base)?;
            if src != dest {
                let mut source =
                    fs::File::open(&src).map_err(|err| SyncError::Io(err.to_string()))?;
                let mut temp = transfer_temp_file(&dest)?;
                std::io::copy(&mut source, &mut temp)
                    .map_err(|err| SyncError::Io(err.to_string()))?;
                require_local_path(&dest, &base)?;
                temp.persist(&dest)
                    .map_err(|err| SyncError::Io(err.to_string()))?;
            }
            self.process_local_event(LocalFsEvent::Created(dest))
                .await?;
            imported += 1;
        }

        if imported > 0 && self.network_detector.is_online() {
            let _ = self.process_queue().await;
        }

        Ok(imported)
    }

    /// Retorna metadados técnicos completos de um objeto (SQLite + arquivo local + configuração S3)
    pub fn get_object_metadata(&self, s3_key: &str) -> Result<ObjectDetailedMetadata, SyncError> {
        let cfg = self.get_config();
        let local_path = self.scoped_local_path(s3_key, &cfg)?;
        let local_exists = local_path.exists() && local_path.is_file();

        let db_entry = self.db.get_file_entry_by_key(s3_key).ok().flatten();

        let size_bytes = if local_exists {
            fs::metadata(&local_path).map(|m| m.len()).unwrap_or(0)
        } else {
            db_entry.as_ref().map(|e| e.size_bytes).unwrap_or(0)
        };

        let local_md5 = if local_exists && size_bytes <= 100 * 1024 * 1024 {
            // Para arquivos pequenos: computar MD5 atual do disco
            compute_md5(&local_path).ok()
        } else {
            // Para arquivos grandes: usar o hash armazenado no registro (computado no último sync)
            db_entry.as_ref().and_then(|e| e.local_hash.clone())
        };

        Ok(ObjectDetailedMetadata {
            s3_key: s3_key.to_string(),
            local_path: local_path.to_string_lossy().to_string(),
            local_exists,
            size_bytes,
            etag: db_entry.as_ref().and_then(|e| e.last_sync_etag.clone()),
            local_md5,
            last_sync_time: db_entry.as_ref().and_then(|e| {
                e.last_sync_time
                    .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            }),
            local_modified_time: db_entry.as_ref().and_then(|e| {
                e.local_modified_time
                    .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            }),
            storage_class: cfg.storage_class,
            server_side_encryption: cfg.server_side_encryption,
        })
    }

    /// Lista as versões remotas disponíveis para um objeto no bucket S3
    pub async fn list_versions_for_key(
        &self,
        s3_key: &str,
    ) -> Result<Vec<S3ObjectVersion>, SyncError> {
        let (cfg, client) = self.configured_s3()?;
        scoped_key(s3_key, &cfg)?;
        client
            .list_object_versions(s3_key)
            .await
            .map_err(SyncError::from)
    }

    /// Restaura uma versão específica (`version_id`) de um objeto do S3 para a pasta local
    pub async fn restore_version_for_key(
        &self,
        s3_key: &str,
        version_id: &str,
    ) -> Result<(), SyncError> {
        let (cfg, client) = self.configured_s3()?;
        let dest = self.scoped_local_path(s3_key, &cfg)?;

        let etag = client
            .download_object_version(s3_key, version_id, &dest)
            .await?;
        let size_bytes = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        self.record_transfer_usage(&cfg, false, size_bytes);
        let now = Utc::now();
        let local_hash = compute_md5(&dest).ok();
        let entry = FileEntry {
            s3_key: s3_key.to_string(),
            local_path: dest.to_string_lossy().to_string(),
            sync_state: SyncState::Synced,
            last_sync_etag: Some(etag),
            local_hash,
            last_sync_time: Some(now),
            local_modified_time: Some(now),
            size_bytes,
        };
        let _ = self.db.upsert_file_entry(&entry);
        self.status_monitor
            .set_file_status(s3_key, SyncState::Synced, size_bytes);
        self.emit(
            "sync:file-status-changed",
            &FileStatusEvent {
                path: s3_key.to_string(),
                state: SyncState::Synced,
            },
        );
        Ok(())
    }

    /// Cria uma nova pasta na estrutura local mapeada
    pub fn create_local_subfolder(
        &self,
        parent_prefix: Option<&str>,
        folder_name: &str,
    ) -> Result<String, SyncError> {
        let clean_name = folder_name.trim().trim_matches('/').trim_matches('\\');
        if clean_name.is_empty() || clean_name == "." || clean_name == ".." {
            return Err(SyncError::Io(
                tr("Invalid folder name.", "Nome de pasta inválido.").to_string(),
            ));
        }
        let cfg = self.get_config();
        let base = PathBuf::from(&cfg.local_path);
        if cfg.local_path.trim().is_empty() {
            return Err(SyncError::Config(
                tr(
                    "The local folder is not configured.",
                    "Pasta local não configurada.",
                )
                .to_string(),
            ));
        }

        let rel_key = match parent_prefix {
            Some(p) if !p.trim().is_empty() => {
                format!("{}/{}", p.trim().trim_matches('/'), clean_name)
            }
            _ => clean_name.to_string(),
        };
        let folder_path = safe_relative_path(&rel_key, &base)?;
        ensure_dir_exists(&base)?;
        require_local_path(&folder_path, &base)?;
        ensure_dir_exists(&folder_path)?;
        Ok(format!("{}/", rel_key))
    }

    fn enqueue_manual_delete(
        &self,
        cfg: &AppConfig,
        key: &str,
        path: &Path,
    ) -> Result<Option<i64>, SyncError> {
        let etag = self
            .db
            .get_file_entry_by_key(key)
            .map_err(|err| SyncError::Queue(err.to_string()))?
            .and_then(|entry| entry.last_sync_etag);
        if path.is_file() {
            self.move_to_local_trash(cfg, key, path)?;
        }
        self.enqueue_and_notify(SyncOperation {
            operation_type: SyncOperationType::Delete,
            s3_key: key.into(),
            local_path: path.to_string_lossy().into_owned(),
            extra: etag,
        })
    }

    /// Exclui um objeto localmente e enfileira a remoção remota no S3
    pub async fn delete_file_and_sync(self: &Arc<Self>, s3_key: &str) -> Result<(), SyncError> {
        // A tela já confirmou esta operação; não classificá-la novamente durante o polling.
        let _guard = self.reconciliation_lock.lock().await;
        self.require_unpaused()?;
        let cfg = self.get_config();
        let local_path = self.scoped_local_path(s3_key, &cfg)?;
        self.clear_deletion_review(s3_key)?;

        self.enqueue_manual_delete(&cfg, s3_key, &local_path)?;
        if self.network_detector.is_online() {
            let _ = self.process_queue().await;
        }
        if !self.has_deletion_review(s3_key)? {
            self.status_monitor.remove_state(s3_key);
        }
        Ok(())
    }

    /// Renomeia ou move um arquivo localmente e sincroniza a operação no S3 (Copy/Upload + Delete antigo)
    pub async fn rename_or_move_file(
        self: &Arc<Self>,
        old_s3_key: &str,
        new_s3_key: &str,
    ) -> Result<String, SyncError> {
        let _guard = self.reconciliation_lock.lock().await;
        self.require_unpaused()?;
        let normalized_new = new_s3_key.trim().to_string();
        let cfg = self.get_config();
        let base = Path::new(&cfg.local_path);
        let old_local = self.scoped_local_path(old_s3_key, &cfg)?;
        let new_local = safe_relative_path(scoped_key(&normalized_new, &cfg)?, base)?;
        require_local_path(&new_local, base)?;
        if normalized_new == old_s3_key {
            return Ok(normalized_new);
        }

        if let Some(parent) = new_local.parent() {
            ensure_dir_exists(parent)?;
        }

        let mut size_bytes = 0u64;
        if old_local.exists() {
            size_bytes = fs::metadata(&old_local).map(|m| m.len()).unwrap_or(0);
            fs::rename(&old_local, &new_local).map_err(|e| SyncError::Io(e.to_string()))?;
        }

        let op = SyncOperation {
            operation_type: SyncOperationType::Move,
            s3_key: old_s3_key.to_string(),
            local_path: new_local.to_string_lossy().to_string(),
            extra: Some(normalized_new.clone()),
        };
        self.enqueue_and_notify(op)?;

        if self.network_detector.is_online() {
            let _ = self.process_queue().await;
        }

        self.status_monitor.remove_state(old_s3_key);
        self.status_monitor
            .set_file_status(&normalized_new, SyncState::Synced, size_bytes);
        self.emit(
            "sync:file-status-changed",
            &FileStatusEvent {
                path: normalized_new.clone(),
                state: SyncState::Synced,
            },
        );

        Ok(normalized_new)
    }

    /// Exclui múltiplos objetos em lote localmente e no bucket S3
    pub async fn batch_delete_files(
        self: &Arc<Self>,
        s3_keys: &[String],
    ) -> Result<usize, SyncError> {
        let _guard = self.reconciliation_lock.lock().await;
        self.require_unpaused()?;
        let cfg = self.get_config();
        let paths = s3_keys
            .iter()
            .map(|key| self.scoped_local_path(key, &cfg))
            .collect::<Result<Vec<_>, _>>()?;
        let mut count = 0usize;
        for (s3_key, local_path) in s3_keys.iter().zip(paths) {
            require_local_path(&local_path, Path::new(&cfg.local_path))?;
            self.clear_deletion_review(s3_key)?;
            if self
                .enqueue_manual_delete(&cfg, s3_key, &local_path)?
                .is_some()
            {
                count += 1;
            }
            self.status_monitor.remove_state(s3_key);
        }

        if count > 0 && self.network_detector.is_online() {
            let _ = self.process_queue().await;
        }
        Ok(count)
    }

    /// Reenfileira múltiplos objetos selecionados para sincronização
    pub async fn batch_resync_files(
        self: &Arc<Self>,
        s3_keys: &[String],
    ) -> Result<usize, SyncError> {
        let cfg = self.get_config();
        let paths = s3_keys
            .iter()
            .map(|key| self.scoped_local_path(key, &cfg))
            .collect::<Result<Vec<_>, _>>()?;
        let mut count = 0usize;
        for (s3_key, local_path) in s3_keys.iter().zip(paths) {
            let op_type = if local_path.exists() {
                SyncOperationType::Upload
            } else {
                SyncOperationType::Download
            };
            let op = SyncOperation {
                operation_type: op_type,
                s3_key: s3_key.clone(),
                local_path: local_path.to_string_lossy().to_string(),
                extra: None,
            };
            if self.enqueue_and_notify(op)?.is_some() {
                count += 1;
            }
        }

        if count > 0 && self.network_detector.is_online() {
            let _ = self.process_queue().await;
        }
        Ok(count)
    }

    /// Gera links pré-assinados (Presigned URLs) em lote para múltiplos objetos
    pub async fn batch_presign_urls(
        &self,
        s3_keys: &[String],
        expires_in_secs: u64,
    ) -> Result<Vec<String>, SyncError> {
        let (cfg, client) = self.configured_s3()?;
        for key in s3_keys {
            scoped_key(key, &cfg)?;
        }
        let mut urls = Vec::with_capacity(s3_keys.len());
        for key in s3_keys {
            let url = client.generate_presigned_url(key, expires_in_secs).await?;
            urls.push(url);
        }
        Ok(urls)
    }

    /// Calcula métricas consolidadas de armazenamento e estimativa de custo mensal S3
    pub fn compute_storage_analytics(&self) -> StorageAnalytics {
        let cfg = self.get_config();
        let all = self.status_monitor.get_all();

        let total_files = all.len();
        let mut total_bytes = 0u64;
        let mut synced_files = 0usize;
        let mut pending_or_syncing_files = 0usize;
        let mut error_files = 0usize;
        let mut ext_map: HashMap<String, (usize, u64)> = HashMap::new();

        for item in &all {
            total_bytes = total_bytes.saturating_add(item.size_bytes);
            match item.state {
                SyncState::Synced => synced_files += 1,
                SyncState::Pending | SyncState::Syncing => pending_or_syncing_files += 1,
                SyncState::Error(_) => error_files += 1,
            }

            let ext = Path::new(&item.path)
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| format!(".{}", s.to_ascii_lowercase()))
                .unwrap_or_else(|| "(sem ext)".to_string());
            let entry = ext_map.entry(ext).or_insert((0, 0));
            entry.0 += 1;
            entry.1 = entry.1.saturating_add(item.size_bytes);
        }

        let mut top_extensions: Vec<ExtensionStat> = ext_map
            .into_iter()
            .map(|(extension, (count, bytes))| ExtensionStat {
                extension,
                count,
                bytes,
            })
            .collect();
        top_extensions.sort_by(|a, b| b.bytes.cmp(&a.bytes));
        top_extensions.truncate(5);

        let gb = (total_bytes as f64) / (1024.0 * 1024.0 * 1024.0);
        let rate_per_gb = match cfg.storage_class.as_str() {
            "STANDARD_IA" => 0.0125,
            "GLACIER_IR" => 0.004,
            "INTELLIGENT_TIERING" => 0.023,
            _ => 0.023,
        };
        let estimated_monthly_usd = (gb * rate_per_gb * 10000.0).round() / 10000.0;

        StorageAnalytics {
            total_files,
            total_bytes,
            synced_files,
            pending_or_syncing_files,
            error_files,
            storage_class: cfg.storage_class,
            estimated_monthly_usd,
            top_extensions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[tokio::test]
    async fn health_requires_complete_checks_and_recovers_after_failures() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new_in_memory().unwrap();
        let queue = Arc::new(QueueManager::new(&db));
        let (client, mock) = S3Client::new_mock("bucket", None);
        let network = NetworkDetector::new();
        let engine = SyncEngine::new(
            AppConfig {
                local_path: dir.path().to_string_lossy().into_owned(),
                ..AppConfig::default()
            },
            Some(client),
            db,
            queue.clone(),
            Arc::new(StatusMonitor::default()),
            network.clone(),
            Arc::new(RecordingEmitter::default()),
        );
        engine.running.store(true, Ordering::SeqCst);
        assert_eq!(engine.health().state, GlobalSyncState::Syncing);
        engine.poll_remote_changes().await.unwrap();
        let first = engine.health();
        assert_eq!(first.state, GlobalSyncState::UpToDate);
        assert!(first.last_success.is_some());
        mock.lock().unwrap().fail_auth = true;
        assert!(engine.poll_remote_changes().await.is_err());
        engine.status_monitor.set_state("done", SyncState::Synced);
        assert_eq!(engine.health().state, GlobalSyncState::Error);
        assert_eq!(engine.health().last_success, first.last_success);
        network.set_online(false);
        engine.poll_remote_changes().await.unwrap();
        assert_eq!(engine.health().state, GlobalSyncState::Offline);
        network.set_online(true);
        assert_eq!(engine.health().state, GlobalSyncState::Syncing);
        mock.lock().unwrap().fail_auth = false;
        engine.poll_remote_changes().await.unwrap();
        assert_eq!(engine.health().state, GlobalSyncState::UpToDate);

        let op = SyncOperation {
            operation_type: SyncOperationType::Upload,
            s3_key: "file".into(),
            local_path: dir.path().join("file").to_string_lossy().into_owned(),
            extra: None,
        };
        queue.enqueue(op.clone()).unwrap();
        assert_eq!(engine.health().queue.pending_count, 1);
        assert_eq!(engine.health().state, GlobalSyncState::Syncing);
        let item = queue.dequeue_next().unwrap().unwrap();
        assert_eq!(engine.health().state, GlobalSyncState::Syncing);
        queue.mark_failed(item.id, "failed").unwrap();
        engine.poll_remote_changes().await.unwrap();
        assert_eq!(engine.health().state, GlobalSyncState::Error);
        queue.enqueue(op).unwrap();
        let retry = queue.dequeue_next().unwrap().unwrap();
        queue.mark_completed(retry.id).unwrap();
        assert_eq!(engine.health().state, GlobalSyncState::UpToDate);
        assert_eq!(queue.requeue_failed_items().unwrap(), 0);

        let entry = SyncEngine::delete_review_entry("file", "file");
        engine
            .save_deletion_review(&entry, None, None, false, false)
            .unwrap();
        engine.status_monitor.clear_all();
        assert!(engine.health().needs_review);
        assert_ne!(engine.health().state, GlobalSyncState::UpToDate);
        engine.clear_deletion_review("file").unwrap();
        dir.close().unwrap();
        assert!(engine.poll_remote_changes().await.is_err());
        assert_eq!(engine.health().verification, Verification::Failed);
        assert_eq!(engine.health().state, GlobalSyncState::Error);
    }

    #[tokio::test]
    async fn upload_conflict_waits_for_choice_and_rechecks_the_reviewed_revision() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new_in_memory().unwrap();
        let queue = Arc::new(QueueManager::new(&db));
        let (client, mock) = S3Client::new_mock("bucket", Some(db.clone()));
        let engine = Arc::new(SyncEngine::new(
            AppConfig {
                local_path: dir.path().to_string_lossy().into_owned(),
                sync_direction: "Bidirectional".into(),
                ..AppConfig::default()
            },
            Some(client.clone()),
            db.clone(),
            queue,
            Arc::new(StatusMonitor::default()),
            NetworkDetector::new(),
            Arc::new(RecordingEmitter::default()),
        ));
        let path = dir.path().join("file.txt");
        let op = SyncOperation {
            s3_key: "file.txt".into(),
            local_path: path.to_string_lossy().into_owned(),
            operation_type: SyncOperationType::Upload,
            extra: None,
        };
        fs::write(&path, b"base").unwrap();
        engine
            .execute_single_operation(&op, &client, dir.path())
            .await
            .unwrap();
        let other = tempfile::NamedTempFile::new().unwrap();
        fs::write(other.path(), b"remote").unwrap();
        client.upload_file("file.txt", other.path()).await.unwrap();
        fs::write(&path, b"local").unwrap();
        engine
            .execute_single_operation(&op, &client, dir.path())
            .await
            .unwrap();
        let conflict = || {
            engine.pending_conflicts.lock().unwrap()[&op.local_path]
                .copy
                .clone()
        };
        let first = conflict();
        assert_eq!(fs::read(&first).unwrap(), b"remote");
        assert_eq!(fs::read(&path).unwrap(), b"local");
        assert_eq!(mock.lock().unwrap().objects["file.txt"].bytes, b"remote");
        engine
            .resolve_conflict_action("both", &op.local_path, &first)
            .unwrap();
        fs::write(other.path(), b"newer").unwrap();
        client.upload_file("file.txt", other.path()).await.unwrap();
        engine.process_queue().await.unwrap();
        let second = conflict();
        assert_ne!(first, second);
        assert_eq!(fs::read(&first).unwrap(), b"remote");
        assert_eq!(fs::read(&second).unwrap(), b"newer");
        assert_eq!(mock.lock().unwrap().objects["file.txt"].bytes, b"newer");
        engine
            .resolve_conflict_action("local", &op.local_path, &second)
            .unwrap();
        engine.process_queue().await.unwrap();
        assert_eq!(mock.lock().unwrap().objects["file.txt"].bytes, b"local");
        assert!(engine.pending_conflicts.lock().unwrap().is_empty());
        client.delete_object("file.txt").await.unwrap();
        fs::write(&path, b"another edit").unwrap();
        engine
            .execute_single_operation(&op, &client, dir.path())
            .await
            .unwrap();
        assert_eq!(engine.deletion_reviews().unwrap().len(), 1);
        assert!(mock.lock().unwrap().objects.is_empty());
    }

    #[tokio::test]
    async fn deleting_a_synced_folder_marker_requires_review() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new_in_memory().unwrap();
        let queue = Arc::new(QueueManager::new(&db));
        let (client, _) = S3Client::new_mock("test-bucket", None);
        let engine = SyncEngine::new(
            AppConfig {
                local_path: root.path().to_str().unwrap().into(),
                sync_direction: "Bidirectional".into(),
                ..AppConfig::default()
            },
            Some(client.clone()),
            db,
            queue,
            Arc::new(StatusMonitor::default()),
            NetworkDetector::new(),
            Arc::new(RecordingEmitter::default()),
        );
        let marker = tempfile::NamedTempFile::new().unwrap();
        let key = "folder/";
        client.upload_file(key, marker.path()).await.unwrap();
        let folder = root.path().join("folder");

        engine.poll_remote_changes().await.unwrap();
        assert!(folder.is_dir());

        for restore in [true, false] {
            fs::remove_dir(&folder).unwrap();
            engine
                .process_local_event(LocalFsEvent::Deleted(folder.clone()))
                .await
                .unwrap();
            engine.poll_remote_changes().await.unwrap();
            assert!(!folder.exists());
            let reviews = engine.deletion_reviews().unwrap();
            assert_eq!(reviews.len(), 1);
            assert_eq!(reviews[0].s3_key, key);
            engine.resolve_deletion(&reviews[0], restore).await.unwrap();
            assert_eq!(folder.is_dir(), restore);
            assert!(engine.deletion_reviews().unwrap().is_empty());
        }

        engine.poll_remote_changes().await.unwrap();
        assert!(!folder.exists());
        assert!(matches!(
            client.head_object(key).await,
            Err(S3Error::ObjectNotFound)
        ));
    }

    #[tokio::test]
    async fn manual_operations_respect_sync_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new_in_memory().unwrap();
        let queue = Arc::new(QueueManager::new(&db));
        let (client, _) = S3Client::new_mock("test-bucket", None);
        let cfg = AppConfig {
            local_path: root.path().to_str().unwrap().into(),
            s3_prefix: Some("team/".into()),
            ..AppConfig::default()
        };
        let engine = Arc::new(SyncEngine::new(
            cfg,
            Some(client.clone()),
            db,
            queue.clone(),
            Arc::new(StatusMonitor::default()),
            NetworkDetector::new(),
            Arc::new(RecordingEmitter::default()),
        ));
        let local = root.path().join("keep.txt");
        let copy = root.path().join("copy.txt");
        fs::write(&local, b"local").unwrap();
        fs::write(&copy, b"remote").unwrap();
        client.upload_file("team/keep.txt", &local).await.unwrap();
        client
            .upload_file("team-other/keep.txt", &local)
            .await
            .unwrap();
        let listed = client.list_objects(Some("team")).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, "team/keep.txt");

        assert!(engine
            .delete_file_and_sync("team-other/keep.txt")
            .await
            .is_err());
        assert!(engine
            .batch_delete_files(&["team/keep.txt".into(), "team/../copy.txt".into()])
            .await
            .is_err());
        assert!(engine
            .rename_or_move_file("team/keep.txt", "other/keep.txt")
            .await
            .is_err());
        assert!(engine
            .presign_object_url("team-other/keep.txt", 3600)
            .await
            .is_err());
        assert!(engine
            .presign_object_url("team/keep.txt", 3600)
            .await
            .is_ok());
        assert!(engine
            .create_local_subfolder(Some("../outside"), "folder")
            .is_err());
        assert!(engine
            .resolve_conflict_action("remote", local.to_str().unwrap(), copy.to_str().unwrap())
            .is_err());
        assert_eq!(fs::read(&local).unwrap(), b"local");
        assert_eq!(fs::read(&copy).unwrap(), b"remote");
        assert_eq!(queue.count_pending().unwrap(), 0);

        engine.record_conflict(
            "team/keep.txt",
            "remote-etag",
            &ConflictInfo {
                file_name: "keep.txt".into(),
                local_path: local.to_str().unwrap().into(),
                conflict_copy_path: copy.to_str().unwrap().into(),
                local_modified: Utc::now(),
                remote_modified: Utc::now(),
                local_size_bytes: 5,
                remote_size_bytes: 6,
            },
        );
        engine
            .resolve_conflict_action("remote", local.to_str().unwrap(), copy.to_str().unwrap())
            .unwrap();
        assert_eq!(fs::read(&local).unwrap(), b"remote");
        assert!(!copy.exists());
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_path_aliases() {
        let base = Path::new("C:/sync");
        for key in [
            "nested/D:/other",
            "file.txt:stream",
            "NUL.txt",
            "folder. /file",
        ] {
            assert!(safe_relative_path(key, base).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_existing_links_and_missing_destinations_below_them() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        assert!(!path_within_sync_folder(&link.join("missing"), root.path()));
    }

    fn arb_s3_key() -> impl Strategy<Value = String> {
        prop::collection::vec("[a-zA-Z0-9][a-zA-Z0-9._-]{0,14}", 1..=5)
            .prop_map(|parts| parts.join("/"))
    }

    fn arb_glob_pattern() -> impl Strategy<Value = String> {
        prop_oneof![
            Just("*.tmp".to_string()),
            Just("*.log".to_string()),
            Just(".DS_Store".to_string()),
            Just("~$*".to_string()),
            Just("*.bak".to_string()),
        ]
    }

    // Feature: amazon-s3-drive, Property 2: S3 key <-> local path round-trip
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]
        #[test]
        fn s3_key_local_path_roundtrip(key in arb_s3_key()) {
            let base = Path::new("/base/drive");
            let local = s3_key_to_local_path(&key, base);
            let restored = local_path_to_s3_key(&local, base);
            prop_assert_eq!(normalize_key(&key), restored);
        }
    }

    // Feature: amazon-s3-drive, Property 8: Exclusion pattern filtering
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]
        #[test]
        fn excluded_files_not_synced(
            filename in "[a-zA-Z0-9_-]{1,20}(\\.(tmp|log|txt|pdf|bak))?",
            patterns in prop::collection::vec(arb_glob_pattern(), 1..=5),
        ) {
            let matches_any = patterns.iter().any(|p| {
                glob::Pattern::new(p).map(|pat| pat.matches(&filename)).unwrap_or(false)
            });
            let path = PathBuf::from(format!("/drive/sub/{}", filename));
            prop_assert_eq!(is_excluded(&path, &patterns), matches_any);
        }
    }

    #[tokio::test]
    async fn test_process_local_event_ignores_excluded_file() {
        let root = tempfile::tempdir().unwrap();
        let db = Database::new_in_memory().unwrap();
        let qm = Arc::new(QueueManager::new(&db));
        let sm = Arc::new(StatusMonitor::default());
        let nd = NetworkDetector::new();
        let emitter = Arc::new(RecordingEmitter::default());

        let mut cfg = AppConfig::default();
        cfg.local_path = root.path().to_str().unwrap().to_owned();
        cfg.exclusion_patterns = vec!["*.tmp".to_string(), ".DS_Store".to_string()];

        let engine = SyncEngine::new(cfg, None, db, Arc::clone(&qm), sm, nd, emitter);

        engine
            .process_local_event(LocalFsEvent::Created(root.path().join("cache.tmp")))
            .await
            .unwrap();
        assert_eq!(qm.count_pending().unwrap(), 0);

        engine
            .process_local_event(LocalFsEvent::Created(root.path().join("valid.txt")))
            .await
            .unwrap();
        assert_eq!(qm.count_pending().unwrap(), 1);
    }

    #[tokio::test]
    async fn test_stop_waits_for_active_transfers() {
        let db = Database::new_in_memory().unwrap();
        let qm = Arc::new(QueueManager::new(&db));
        let sm = Arc::new(StatusMonitor::default());
        let nd = NetworkDetector::new();
        let emitter = Arc::new(RecordingEmitter::default());
        let engine = Arc::new(SyncEngine::new(
            AppConfig::default(),
            None,
            db,
            qm,
            sm,
            nd,
            emitter,
        ));

        // Simular transferência em andamento que termina após 60ms
        let active = engine.active_transfers_count();
        active.store(1, Ordering::SeqCst);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            active.store(0, Ordering::SeqCst);
        });

        engine.stop().await.unwrap();
        assert_eq!(engine.active_transfers_count().load(Ordering::SeqCst), 0);
    }
}
