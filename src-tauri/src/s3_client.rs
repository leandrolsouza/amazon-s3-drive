use crate::config_parser::{parse_s3_endpoint, s3_endpoint_error};
use crate::db::Database;
use crate::language::tr;
use crate::models::{
    AwsCredentials, CompletedPart, MultipartSource, MultipartState, PartRange, S3Error, S3ObjectInfo,
    S3ObjectVersion,
};
use aws_credential_types::Credentials;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{
    CompletedMultipartUpload, CompletedPart as SdkCompletedPart, ServerSideEncryption, StorageClass,
};
use chrono::{DateTime, Duration, Utc};
use md5::{Digest, Md5};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncWriteExt;

pub(crate) const TRANSFER_TEMP_PREFIX: &str = ".s3-drive-transfer-";

pub(crate) fn transfer_temp_file(dest: &Path) -> Result<tempfile::NamedTempFile, S3Error> {
    let parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    tempfile::Builder::new()
        .prefix(TRANSFER_TEMP_PREFIX)
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|err| S3Error::Io(err.to_string()))
}

fn object_prefix(prefix: Option<&str>) -> Option<String> {
    prefix
        .map(|prefix| prefix.trim_matches('/'))
        .filter(|prefix| !prefix.is_empty())
        .map(|prefix| format!("{prefix}/"))
}

pub const MIN_PART_SIZE: u64 = 5 * 1024 * 1024; // 5 MB
pub const DEFAULT_PART_SIZE: u64 = 8 * 1024 * 1024; // 8 MB
pub const MULTIPART_THRESHOLD: u64 = 100 * 1024 * 1024; // 100 MB

#[derive(Clone, Copy)]
pub(crate) enum UploadGuard<'a> {
    Unconditional,
    Restore,
    Sync(Option<&'a str>),
}

impl UploadGuard<'_> {
    fn if_match(self) -> Option<String> {
        match self {
            Self::Sync(Some(etag)) => Some(format!("\"{}\"", normalize_etag(etag))),
            _ => None,
        }
    }

    fn if_none_match(self) -> Option<String> {
        matches!(self, Self::Restore | Self::Sync(None)).then(|| "*".into())
    }

    fn permits(self, current: Option<&MockObject>) -> bool {
        match self {
            Self::Unconditional => true,
            Self::Restore | Self::Sync(None) => current.is_none(),
            Self::Sync(Some(etag)) => {
                current.is_some_and(|obj| normalize_etag(&obj.etag) == normalize_etag(etag))
            }
        }
    }

    fn rejected(self, status: Option<u16>) -> bool {
        match status {
            Some(409 | 412) => !matches!(self, Self::Unconditional),
            Some(404) => matches!(self, Self::Sync(Some(_))),
            _ => false,
        }
    }
}

fn source_changed() -> S3Error {
    S3Error::MultipartInvalid(
        tr("File changed during upload.", "O arquivo mudou durante o envio.").into(),
    )
}

fn incomplete_listing() -> S3Error {
    S3Error::Sdk(tr("Incomplete S3 listing.", "Listagem do S3 incompleta.").into())
}

fn next_page(
    truncated: Option<bool>,
    token: Option<&str>,
    seen: &mut std::collections::HashSet<String>,
) -> Result<Option<String>, S3Error> {
    if !truncated.ok_or_else(incomplete_listing)? {
        return Ok(None);
    }
    let token = token
        .filter(|value| !value.is_empty())
        .ok_or_else(incomplete_listing)?;
    if !seen.insert(token.to_owned()) {
        return Err(incomplete_listing());
    }
    Ok(Some(token.to_owned()))
}

impl MultipartSource {
    fn check_metadata(&self, path: &Path) -> Result<(), S3Error> {
        let meta = fs::metadata(path).map_err(|e| S3Error::Io(e.to_string()))?;
        if meta.len() != self.size || meta.modified().ok() != Some(self.modified) {
            return Err(source_changed());
        }
        Ok(())
    }
}

fn can_resume(
    state: &MultipartState,
    key: &str,
    path: &Path,
    source: &MultipartSource,
    parts: &[PartRange],
    now: DateTime<Utc>,
) -> bool {
    let age = now.signed_duration_since(state.created_at);
    age >= Duration::zero()
        && age < Duration::hours(24)
        && state.s3_key == key
        && !state.upload_id.is_empty()
        && Path::new(&state.local_path) == path
        && state.source.as_ref() == Some(source)
        && state.completed_parts.len() <= parts.len()
        && state.completed_parts.iter().zip(parts).all(|(done, part)| {
            done.part_number == part.part_number
                && done.byte_offset == part.offset
                && done.size == part.size
                && !done.etag.is_empty()
        })
}

#[derive(Debug, Clone)]
pub struct MockObject {
    pub bytes: Vec<u8>,
    pub etag: String,
    pub last_modified: DateTime<Utc>,
}

#[derive(Debug, Default)]
pub struct MockS3Backend {
    pub objects: HashMap<String, MockObject>,
    pub fail_auth: bool,
    pub corrupt_downloads: bool,
    pub multipart_uploads: Vec<(String, Vec<CompletedPart>)>,
    pub aborted_uploads: Vec<String>,
    pub fail_delete: bool,
}

#[derive(Clone)]
enum ClientBackend {
    Aws(aws_sdk_s3::Client),
    Mock(Arc<Mutex<MockS3Backend>>),
}

#[derive(Clone)]
pub struct S3Client {
    backend: ClientBackend,
    bucket: String,
    db: Option<Database>,
    storage_class: String,
    server_side_encryption: bool,
    bandwidth_limit_kbps: u64,
}

pub fn normalize_etag(etag: &str) -> String {
    etag.trim().trim_matches('"').to_string()
}

pub fn compute_md5_bytes(bytes: &[u8]) -> String {
    let mut hasher = Md5::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

pub fn compute_md5(path: &Path) -> Result<String, S3Error> {
    let mut file = File::open(path).map_err(|e| S3Error::Io(e.to_string()))?;
    let mut hasher = Md5::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| S3Error::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn validate_checksum_bytes(bytes: &[u8], etag: &str) -> bool {
    let normalized = normalize_etag(etag);
    // Para objetos enviados via multipart, o ETag tem sufixo "-N"
    if normalized.contains('-') {
        return !normalized.is_empty();
    }
    compute_md5_bytes(bytes).eq_ignore_ascii_case(&normalized)
}

pub fn validate_checksum(path: &Path, etag: &str) -> Result<bool, S3Error> {
    let normalized = normalize_etag(etag);
    if normalized.contains('-') {
        return Ok(!normalized.is_empty());
    }
    let file_md5 = compute_md5(path)?;
    Ok(file_md5.eq_ignore_ascii_case(&normalized))
}

/// Cria o diretório e seus pais preservando arquivos existentes.
pub fn ensure_dir_exists(dir: &Path) -> Result<(), S3Error> {
    if dir.as_os_str().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(dir).map_err(|e| S3Error::Io(e.to_string()))
}

impl S3Client {
    pub async fn new(
        creds: &AwsCredentials,
        bucket: String,
        db: Option<Database>,
    ) -> Result<Self, S3Error> {
        Self::new_with_options(creds, bucket, db, None, false).await
    }

    pub async fn new_with_options(
        creds: &AwsCredentials,
        bucket: String,
        db: Option<Database>,
        endpoint_url: Option<String>,
        force_path_style: bool,
    ) -> Result<Self, S3Error> {
        let endpoint = parse_s3_endpoint(endpoint_url.as_deref())
            .map_err(|_| S3Error::Sdk(s3_endpoint_error().into()))?;
        let region = aws_config::Region::new(creds.region.clone());
        let sdk_config = if creds.use_iam_role {
            aws_config::defaults(aws_config::BehaviorVersion::latest())
                .region(region)
                .load()
                .await
        } else {
            let credentials = Credentials::new(
                creds.access_key_id.clone(),
                creds.secret_access_key.clone(),
                creds.session_token.clone(),
                None,
                "amazon-s3-drive",
            );
            aws_config::defaults(aws_config::BehaviorVersion::latest())
                .region(region)
                .credentials_provider(credentials)
                .load()
                .await
        };

        let local_http = endpoint.as_ref().is_some_and(|url| url.scheme() == "http");
        let mut s3_config_builder = aws_sdk_s3::config::Builder::from(&sdk_config)
            .force_path_style(force_path_style || local_http);
        s3_config_builder.set_endpoint_url(endpoint.map(|url| url.to_string()));

        let inner = aws_sdk_s3::Client::from_conf(s3_config_builder.build());
        Ok(Self {
            backend: ClientBackend::Aws(inner),
            bucket,
            db,
            storage_class: "STANDARD".to_string(),
            server_side_encryption: false,
            bandwidth_limit_kbps: 0,
        })
    }

    pub fn with_storage_options(mut self, storage_class: &str, sse: bool) -> Self {
        if !storage_class.trim().is_empty() {
            self.storage_class = storage_class.trim().to_string();
        }
        self.server_side_encryption = sse;
        self
    }

    pub fn with_bandwidth_limit(mut self, limit_kbps: u64) -> Self {
        self.bandwidth_limit_kbps = limit_kbps;
        self
    }

    async fn apply_bandwidth_throttle(&self, bytes_count: u64) {
        if self.bandwidth_limit_kbps > 0 && bytes_count > 0 {
            let bytes_per_sec = (self.bandwidth_limit_kbps as f64) * 1024.0;
            let delay_ms = ((bytes_count as f64 / bytes_per_sec) * 1000.0).min(15_000.0) as u64;
            if delay_ms > 5 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
        }
    }

    fn sdk_storage_class(&self) -> StorageClass {
        StorageClass::from(self.storage_class.as_str())
    }

    pub fn new_mock(bucket: &str, db: Option<Database>) -> (Self, Arc<Mutex<MockS3Backend>>) {
        let mock = Arc::new(Mutex::new(MockS3Backend::default()));
        let client = Self {
            backend: ClientBackend::Mock(Arc::clone(&mock)),
            bucket: bucket.to_string(),
            db,
            storage_class: "STANDARD".to_string(),
            server_side_encryption: false,
            bandwidth_limit_kbps: 0,
        };
        (client, mock)
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    pub(crate) fn uses_network(&self) -> bool {
        matches!(&self.backend, ClientBackend::Aws(_))
    }

    /// Determina se o arquivo requer multipart (tamanho > 100 MB) — Requisito 2.6
    pub fn requires_multipart(file_size: u64) -> bool {
        file_size > MULTIPART_THRESHOLD
    }

    /// Calcula as partes para multipart upload (todas >= 5 MB, exceto a última) — Requisito 2.6
    pub fn compute_parts(file_size: u64, part_size: u64) -> Vec<PartRange> {
        if file_size == 0 {
            return Vec::new();
        }
        let min_for_10k = (file_size + 9_999) / 10_000;
        let effective_part_size = part_size.max(MIN_PART_SIZE).max(min_for_10k);

        let mut parts = Vec::new();
        let mut offset = 0u64;
        let mut part_number = 1i32;

        while offset < file_size {
            let remaining = file_size - offset;
            let size = remaining.min(effective_part_size);
            parts.push(PartRange {
                part_number,
                offset,
                size,
            });
            offset += size;
            part_number += 1;
        }

        parts
    }

    pub async fn test_access(&self) -> Result<(), S3Error> {
        self.test_prefix_access(None).await
    }

    pub(crate) async fn test_prefix_access(&self, prefix: Option<&str>) -> Result<(), S3Error> {
        match &self.backend {
            ClientBackend::Aws(client) => {
                client
                    .list_objects_v2()
                    .bucket(&self.bucket)
                    .set_prefix(object_prefix(prefix))
                    .max_keys(1)
                    .send()
                    .await
                    .map_err(|e| S3Error::Auth(e.to_string()))?;
                Ok(())
            }
            ClientBackend::Mock(mock) => {
                let guard = mock.lock().unwrap();
                if guard.fail_auth {
                    return Err(S3Error::Auth(
                        "InvalidAccessKeyId or AccessDenied".to_string(),
                    ));
                }
                Ok(())
            }
        }
    }

    pub(crate) async fn discover_buckets(&self) -> Result<Vec<(String, Option<String>)>, S3Error> {
        use aws_sdk_s3::error::ProvideErrorMetadata;

        let ClientBackend::Aws(client) = &self.backend else {
            return Err(S3Error::Sdk(
                tr("An AWS client is required.", "Cliente AWS necessário.").into(),
            ));
        };
        let mut pages = client
            .list_buckets()
            .max_buckets(1000)
            .into_paginator()
            .send();
        let mut buckets = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|error| {
                S3Error::Sdk(
                    error
                        .as_service_error()
                        .and_then(|err| err.code())
                        .unwrap_or(tr("Could not list buckets.", "Falha ao listar os buckets."))
                        .to_string(),
                )
            })?;
            buckets.extend(page.buckets().iter().filter_map(|bucket| {
                Some((
                    bucket.name()?.to_owned(),
                    bucket.bucket_region().map(str::to_owned),
                ))
            }));
        }
        buckets.sort_unstable();
        Ok(buckets)
    }

    pub(crate) async fn create_private_bucket(&self, region: &str) -> Result<(), S3Error> {
        use aws_sdk_s3::error::ProvideErrorMetadata;
        use aws_sdk_s3::types::{BucketLocationConstraint, CreateBucketConfiguration};

        let ClientBackend::Aws(client) = &self.backend else {
            return Err(S3Error::Sdk(
                tr("An AWS client is required.", "Cliente AWS necessário.").into(),
            ));
        };
        // Em us-east-1, repetir CreateBucket em um bucket próprio pode alterar ACLs legadas.
        if region == "us-east-1" {
            match client.head_bucket().bucket(&self.bucket).send().await {
                Err(error)
                    if error
                        .raw_response()
                        .is_some_and(|r| r.status().as_u16() == 404) => {}
                _ => return Err(S3Error::Sdk(
                    tr(
                        "The name is already in use or its availability could not be confirmed.",
                        "O nome já está em uso ou não foi possível confirmar sua disponibilidade.",
                    )
                    .into(),
                )),
            }
        }
        let mut request = client.create_bucket().bucket(&self.bucket);
        if region != "us-east-1" {
            request = request.create_bucket_configuration(
                CreateBucketConfiguration::builder()
                    .location_constraint(BucketLocationConstraint::from(region))
                    .build(),
            );
        }
        // Preserva os padrões do S3 de bloqueio de acesso público e ACLs desativadas.
        request.send().await.map_err(|error| {
            let code = error.as_service_error().and_then(|err| err.code());
            let message = match code {
                Some("BucketAlreadyExists") => tr("This bucket name is already in use.", "Esse nome de bucket já está em uso."),
                Some("BucketAlreadyOwnedByYou") => tr("This bucket already exists in your account. Add it as an existing bucket.", "Esse bucket já existe na sua conta. Adicione-o como existente."),
                Some("AccessDenied") => tr("The AWS identity requires s3:CreateBucket.", "A identidade AWS precisa de s3:CreateBucket."),
                Some(code) => code,
                None => tr("S3 did not confirm creation. Check the bucket list before trying again.", "O S3 não confirmou a criação. Consulte a lista de buckets antes de tentar novamente."),
            };
            S3Error::Sdk(message.into())
        })?;
        Ok(())
    }

    pub async fn list_objects(&self, prefix: Option<&str>) -> Result<Vec<S3ObjectInfo>, S3Error> {
        let prefix = object_prefix(prefix);
        match &self.backend {
            ClientBackend::Aws(client) => {
                let mut result = Vec::new();
                let mut continuation_token: Option<String> = None;
                let mut seen = std::collections::HashSet::new();

                loop {
                    let mut req = client.list_objects_v2().bucket(&self.bucket);
                    if let Some(prefix) = prefix.as_deref() {
                        req = req.prefix(prefix);
                    }
                    if let Some(ref token) = continuation_token {
                        req = req.continuation_token(token);
                    }

                    let resp = req.send().await.map_err(|e| S3Error::Sdk(e.to_string()))?;

                    for obj in resp.contents() {
                        if let Some(key) = obj.key().filter(|key| !key.is_empty()) {
                            let etag = obj.e_tag().map(normalize_etag).unwrap_or_default();
                            let size = obj.size().unwrap_or(0).max(0) as u64;
                            let last_modified = obj
                                .last_modified()
                                .and_then(|dt| {
                                    DateTime::<Utc>::from_timestamp(dt.secs(), dt.subsec_nanos())
                                })
                                .unwrap_or_else(Utc::now);

                            result.push(S3ObjectInfo {
                                key: key.to_string(),
                                etag,
                                size,
                                last_modified,
                            });
                        } else {
                            return Err(incomplete_listing());
                        }
                    }

                    continuation_token = next_page(
                        resp.is_truncated(),
                        resp.next_continuation_token(),
                        &mut seen,
                    )?;
                    if continuation_token.is_none() {
                        break;
                    }
                }

                Ok(result)
            }
            ClientBackend::Mock(mock) => {
                let guard = mock.lock().unwrap();
                if guard.fail_auth {
                    return Err(S3Error::Auth("Credentials expired".to_string()));
                }
                let mut list: Vec<S3ObjectInfo> = guard
                    .objects
                    .iter()
                    .filter(|(k, _)| match prefix.as_deref() {
                        Some(p) => k.starts_with(p),
                        _ => true,
                    })
                    .map(|(k, v)| S3ObjectInfo {
                        key: k.clone(),
                        etag: normalize_etag(&v.etag),
                        size: v.bytes.len() as u64,
                        last_modified: v.last_modified,
                    })
                    .collect();
                list.sort_by(|a, b| a.key.cmp(&b.key));
                Ok(list)
            }
        }
    }

    pub async fn head_object(&self, key: &str) -> Result<S3ObjectInfo, S3Error> {
        match &self.backend {
            ClientBackend::Aws(client) => {
                let resp = client
                    .head_object()
                    .bucket(&self.bucket)
                    .key(key)
                    .send()
                    .await
                    .map_err(|err| {
                        match err
                            .raw_response()
                            .map(|response| response.status().as_u16())
                        {
                            Some(404) => S3Error::ObjectNotFound,
                            _ => S3Error::Sdk(err.to_string()),
                        }
                    })?;

                let etag = resp.e_tag().map(normalize_etag).unwrap_or_default();
                let size = resp.content_length().unwrap_or(0).max(0) as u64;
                let last_modified = resp
                    .last_modified()
                    .and_then(|dt| DateTime::<Utc>::from_timestamp(dt.secs(), dt.subsec_nanos()))
                    .unwrap_or_else(Utc::now);

                Ok(S3ObjectInfo {
                    key: key.to_string(),
                    etag,
                    size,
                    last_modified,
                })
            }
            ClientBackend::Mock(mock) => {
                let guard = mock.lock().unwrap();
                let obj = guard.objects.get(key).ok_or(S3Error::ObjectNotFound)?;
                Ok(S3ObjectInfo {
                    key: key.to_string(),
                    etag: normalize_etag(&obj.etag),
                    size: obj.bytes.len() as u64,
                    last_modified: obj.last_modified,
                })
            }
        }
    }

    pub async fn delete_object(&self, key: &str) -> Result<(), S3Error> {
        match &self.backend {
            ClientBackend::Aws(client) => {
                client
                    .delete_object()
                    .bucket(&self.bucket)
                    .key(key)
                    .send()
                    .await
                    .map_err(|e| S3Error::Sdk(e.to_string()))?;
                Ok(())
            }
            ClientBackend::Mock(mock) => {
                let mut guard = mock.lock().unwrap();
                if guard.fail_delete {
                    return Err(S3Error::Sdk("Simulated delete error".to_string()));
                }
                guard.objects.remove(key);
                Ok(())
            }
        }
    }

    /// Exclusão condicional: uma edição concorrente nunca deve ser apagada pela decisão anterior.
    pub async fn delete_object_if_match(&self, key: &str, etag: &str) -> Result<(), S3Error> {
        match &self.backend {
            ClientBackend::Aws(client) => {
                client
                    .delete_object()
                    .bucket(&self.bucket)
                    .key(key)
                    .if_match(format!("\"{}\"", normalize_etag(etag)))
                    .send()
                    .await
                    .map_err(|err| {
                        match err
                            .raw_response()
                            .map(|response| response.status().as_u16())
                        {
                            Some(404 | 409 | 412) => S3Error::PreconditionFailed,
                            _ => S3Error::Sdk(err.to_string()),
                        }
                    })?;
                Ok(())
            }
            ClientBackend::Mock(mock) => {
                let mut guard = mock.lock().unwrap();
                if guard.fail_delete {
                    return Err(S3Error::Sdk(
                        tr("Could not delete the object.", "Falha ao excluir o objeto.").into(),
                    ));
                }
                if guard.objects.get(key).map(|o| normalize_etag(&o.etag))
                    != Some(normalize_etag(etag))
                {
                    return Err(S3Error::PreconditionFailed);
                }
                guard.objects.remove(key);
                Ok(())
            }
        }
    }

    pub async fn copy_object(&self, src: &str, dst: &str) -> Result<(), S3Error> {
        self.copy_object_matching(src, dst, None).await
    }

    pub(crate) async fn copy_object_matching(
        &self,
        src: &str,
        dst: &str,
        etag: Option<&str>,
    ) -> Result<(), S3Error> {
        match &self.backend {
            ClientBackend::Aws(client) => {
                let copy_source: String = format!("{}/{}", self.bucket, src)
                    .bytes()
                    .map(|byte| {
                        if byte.is_ascii_alphanumeric() || b"/-_.~".contains(&byte) {
                            (byte as char).to_string()
                        } else {
                            format!("%{byte:02X}")
                        }
                    })
                    .collect();
                client
                    .copy_object()
                    .bucket(&self.bucket)
                    .copy_source(copy_source)
                    .key(dst)
                    .set_copy_source_if_match(
                        etag.map(|tag| format!("\"{}\"", normalize_etag(tag))),
                    )
                    .send()
                    .await
                    .map_err(|e| match e.raw_response().map(|r| r.status().as_u16()) {
                        Some(404 | 412) if etag.is_some() => S3Error::PreconditionFailed,
                        _ => S3Error::Sdk(e.to_string()),
                    })?;
                Ok(())
            }
            ClientBackend::Mock(mock) => {
                let mut guard = mock.lock().unwrap();
                let existing = guard
                    .objects
                    .get(src)
                    .cloned()
                    .ok_or(S3Error::ObjectNotFound)?;
                if etag.is_some_and(|tag| normalize_etag(tag) != normalize_etag(&existing.etag)) {
                    return Err(S3Error::PreconditionFailed);
                }
                guard.objects.insert(dst.to_string(), existing);
                Ok(())
            }
        }
    }

    pub async fn upload_file(&self, key: &str, path: &Path) -> Result<String, S3Error> {
        self.put_file(key, path, UploadGuard::Unconditional)
            .await
            .map(|(etag, _)| etag)
    }

    pub(crate) async fn upload_if_absent(&self, key: &str, path: &Path) -> Result<String, S3Error> {
        let size = fs::metadata(path)
            .map_err(|err| S3Error::Io(err.to_string()))?
            .len();
        if Self::requires_multipart(size) {
            return self
                .upload_parts(key, path, None, |_, _| {}, UploadGuard::Restore)
                .await
                .map(|(etag, _)| etag);
        }
        self.put_file(key, path, UploadGuard::Restore)
            .await
            .map(|(etag, _)| etag)
    }

    pub(crate) async fn put_file(
        &self,
        key: &str,
        path: &Path,
        condition: UploadGuard<'_>,
    ) -> Result<(String, String), S3Error> {
        let bytes = fs::read(path).map_err(|e| S3Error::Io(e.to_string()))?;
        self.apply_bandwidth_throttle(bytes.len() as u64).await;
        let computed_etag = compute_md5_bytes(&bytes);

        match &self.backend {
            ClientBackend::Aws(client) => {
                let body = ByteStream::from(bytes);
                let mut req = client
                    .put_object()
                    .bucket(&self.bucket)
                    .key(key)
                    .storage_class(self.sdk_storage_class())
                    .set_if_match(condition.if_match())
                    .set_if_none_match(condition.if_none_match())
                    .body(body);
                if self.server_side_encryption {
                    req = req.server_side_encryption(ServerSideEncryption::Aes256);
                }
                let resp = req.send().await.map_err(|e| {
                    match e.raw_response().map(|r| r.status().as_u16()) {
                        status if condition.rejected(status) => S3Error::PreconditionFailed,
                        _ => S3Error::Sdk(e.to_string()),
                    }
                })?;
                let etag = resp
                    .e_tag()
                    .map(normalize_etag)
                    .unwrap_or_else(|| computed_etag.clone());
                Ok((etag, computed_etag))
            }
            ClientBackend::Mock(mock) => {
                let mut guard = mock.lock().unwrap();
                if guard.fail_auth {
                    return Err(S3Error::Auth("AccessDenied".to_string()));
                }
                if !condition.permits(guard.objects.get(key)) {
                    return Err(S3Error::PreconditionFailed);
                }
                guard.objects.insert(
                    key.to_string(),
                    MockObject {
                        bytes,
                        etag: computed_etag.clone(),
                        last_modified: Utc::now(),
                    },
                );
                Ok((computed_etag.clone(), computed_etag))
            }
        }
    }

    pub async fn upload_multipart(
        &self,
        key: &str,
        path: &Path,
        resume: Option<MultipartState>,
    ) -> Result<String, S3Error> {
        self.upload_multipart_with_progress(key, path, resume, |_, _| {})
            .await
    }

    pub async fn upload_multipart_with_progress<F>(
        &self,
        key: &str,
        path: &Path,
        resume: Option<MultipartState>,
        on_progress: F,
    ) -> Result<String, S3Error>
    where
        F: FnMut(u64, u64),
    {
        self.upload_parts(key, path, resume, on_progress, UploadGuard::Unconditional)
            .await
            .map(|(etag, _)| etag)
    }

    async fn discard_upload(&self, state: &MultipartState, condition: UploadGuard<'_>) {
        match &self.backend {
            ClientBackend::Aws(client) => {
                let _ = client
                    .abort_multipart_upload()
                    .bucket(&self.bucket)
                    .key(&state.s3_key)
                    .upload_id(&state.upload_id)
                    .send()
                    .await;
            }
            ClientBackend::Mock(mock) => {
                mock.lock()
                    .unwrap()
                    .aborted_uploads
                    .push(state.upload_id.clone());
            }
        }
        if let Some(db) = self
            .db
            .as_ref()
            .filter(|_| !matches!(condition, UploadGuard::Restore))
        {
            let _ = db.delete_multipart_state(&state.s3_key);
        }
    }

    pub(crate) async fn upload_parts<F>(
        &self,
        key: &str,
        path: &Path,
        resume: Option<MultipartState>,
        mut on_progress: F,
        condition: UploadGuard<'_>,
    ) -> Result<(String, String), S3Error>
    where
        F: FnMut(u64, u64),
    {
        let metadata = fs::metadata(path).map_err(|e| S3Error::Io(e.to_string()))?;
        let file_size = metadata.len();
        let parts = Self::compute_parts(file_size, DEFAULT_PART_SIZE);

        let input = path.to_owned();
        let source = MultipartSource {
            size: file_size,
            modified: metadata
                .modified()
                .map_err(|e| S3Error::Io(e.to_string()))?,
            md5: tokio::task::spawn_blocking(move || compute_md5(&input))
                .await
                .map_err(|e| S3Error::Io(e.to_string()))??,
        };
        source.check_metadata(path)?;
        let now = Utc::now();
        let valid_resume = match resume {
            Some(state) if can_resume(&state, key, path, &source, &parts, now) => Some(state),
            Some(state) if state.s3_key == key => {
                self.discard_upload(&state, condition).await;
                None
            }
            _ => None,
        };

        let mut state = if let Some(existing) = valid_resume {
            existing
        } else {
            let upload_id = match &self.backend {
                ClientBackend::Aws(client) => {
                    let mut req = client
                        .create_multipart_upload()
                        .bucket(&self.bucket)
                        .key(key)
                        .storage_class(self.sdk_storage_class());
                    if self.server_side_encryption {
                        req = req.server_side_encryption(ServerSideEncryption::Aes256);
                    }
                    let resp = req.send().await.map_err(|e| S3Error::Sdk(e.to_string()))?;
                    resp.upload_id()
                        .ok_or_else(|| S3Error::Sdk("Missing upload_id".to_string()))?
                        .to_string()
                }
                ClientBackend::Mock(_) => format!("mock-upload-{}", now.timestamp_millis()),
            };

            MultipartState {
                s3_key: key.to_string(),
                upload_id,
                local_path: path.to_string_lossy().to_string(),
                created_at: now,
                source: Some(source.clone()),
                completed_parts: Vec::new(),
            }
        };

        let db = self
            .db
            .as_ref()
            .filter(|_| !matches!(condition, UploadGuard::Restore));
        if let Some(db) = db {
            let _ = db.save_multipart_state(&state);
        }

        let result = self
            .send_parts(
                key,
                path,
                parts,
                file_size,
                &mut state,
                &mut on_progress,
                condition,
            )
            .await;
        if (matches!(condition, UploadGuard::Restore) && result.is_err())
            || matches!(
                result,
                Err(S3Error::MultipartInvalid(_) | S3Error::PreconditionFailed)
            )
        {
            self.discard_upload(&state, condition).await;
        } else if result.is_ok() {
            if let Some(db) = db {
                let _ = db.delete_multipart_state(key);
            }
        }
        result.map(|etag| (etag, source.md5))
    }

    async fn send_parts(
        &self,
        key: &str,
        path: &Path,
        parts: Vec<PartRange>,
        file_size: u64,
        state: &mut MultipartState,
        on_progress: &mut impl FnMut(u64, u64),
        condition: UploadGuard<'_>,
    ) -> Result<String, S3Error> {
        let mut file = File::open(path).map_err(|e| S3Error::Io(e.to_string()))?;
        let mut full_bytes_for_mock = Vec::new();
        let mut bytes_sent = 0u64;
        let source = state.source.as_ref().ok_or_else(source_changed)?;
        let mut digest = Md5::new();
        let resumed = state.completed_parts.len();

        for (index, part) in parts.iter().enumerate() {
            source.check_metadata(path)?;
            let mut buf = vec![0u8; part.size as usize];
            file.read_exact(&mut buf)
                .map_err(|e| S3Error::Io(e.to_string()))?;
            digest.update(&buf);
            let local_md5 = compute_md5_bytes(&buf);
            if index < resumed {
                if state.completed_parts[index].local_md5 != local_md5 {
                    return Err(source_changed());
                }
                if matches!(self.backend, ClientBackend::Mock(_)) {
                    full_bytes_for_mock.extend_from_slice(&buf);
                }
                bytes_sent = bytes_sent.saturating_add(part.size);
                on_progress(bytes_sent, file_size);
                continue;
            }

            let part_etag = match &self.backend {
                ClientBackend::Aws(client) => {
                    let resp = client
                        .upload_part()
                        .bucket(&self.bucket)
                        .key(key)
                        .upload_id(&state.upload_id)
                        .part_number(part.part_number)
                        .body(ByteStream::from(buf))
                        .send()
                        .await
                        .map_err(|e| S3Error::Sdk(e.to_string()))?;
                    resp.e_tag().map(normalize_etag).unwrap_or_default()
                }
                ClientBackend::Mock(_) => {
                    full_bytes_for_mock.extend_from_slice(&buf);
                    local_md5.clone()
                }
            };

            state.completed_parts.push(CompletedPart {
                part_number: part.part_number,
                etag: part_etag,
                local_md5,
                byte_offset: part.offset,
                size: part.size,
            });

            bytes_sent = bytes_sent.saturating_add(part.size);
            on_progress(bytes_sent, file_size);
            self.apply_bandwidth_throttle(part.size).await;

            if let Some(db) = self
                .db
                .as_ref()
                .filter(|_| !matches!(condition, UploadGuard::Restore))
            {
                let _ = db.save_multipart_state(state);
            }
        }

        source.check_metadata(path)?;
        if format!("{:x}", digest.finalize()) != source.md5 {
            return Err(source_changed());
        }
        let final_etag = match &self.backend {
            ClientBackend::Aws(client) => {
                let sdk_parts: Vec<SdkCompletedPart> = state
                    .completed_parts
                    .iter()
                    .map(|cp| {
                        SdkCompletedPart::builder()
                            .part_number(cp.part_number)
                            .e_tag(&cp.etag)
                            .build()
                    })
                    .collect();

                let completed_upload = CompletedMultipartUpload::builder()
                    .set_parts(Some(sdk_parts))
                    .build();

                let resp = client
                    .complete_multipart_upload()
                    .bucket(&self.bucket)
                    .key(key)
                    .upload_id(&state.upload_id)
                    .multipart_upload(completed_upload)
                    .set_if_match(condition.if_match())
                    .set_if_none_match(condition.if_none_match())
                    .send()
                    .await
                    .map_err(|e| match e.raw_response().map(|r| r.status().as_u16()) {
                        status if condition.rejected(status) => S3Error::PreconditionFailed,
                        _ => S3Error::Sdk(e.to_string()),
                    })?;

                resp.e_tag().map(normalize_etag).unwrap_or_default()
            }
            ClientBackend::Mock(mock) => {
                let etag = compute_md5_bytes(&full_bytes_for_mock);
                let mut guard = mock.lock().unwrap();
                if !condition.permits(guard.objects.get(key)) {
                    return Err(S3Error::PreconditionFailed);
                }
                guard
                    .multipart_uploads
                    .push((key.to_string(), state.completed_parts.clone()));
                guard.objects.insert(
                    key.to_string(),
                    MockObject {
                        bytes: full_bytes_for_mock,
                        etag: etag.clone(),
                        last_modified: Utc::now(),
                    },
                );
                etag
            }
        };

        Ok(final_etag)
    }

    pub async fn download_file(&self, key: &str, dest: &Path) -> Result<String, S3Error> {
        // Objetos marcadores de diretório no S3 (terminados em '/') devem criar apenas a pasta local
        if key.ends_with('/') {
            ensure_dir_exists(dest)?;
            return Ok(String::new());
        }

        let (temp, etag) = self.download_to_temp(key, dest).await?;
        temp.persist(dest).map_err(|e| S3Error::Io(e.to_string()))?;
        Ok(etag)
    }

    pub(crate) async fn download_to_temp(
        &self,
        key: &str,
        dest: &Path,
    ) -> Result<(tempfile::NamedTempFile, String), S3Error> {
        self.stage_download(key, dest)
            .await
            .map(|(temp, etag, _)| (temp, etag))
    }

    pub(crate) async fn stage_download(
        &self,
        key: &str,
        dest: &Path,
    ) -> Result<(tempfile::NamedTempFile, String, String), S3Error> {
        if let Some(parent) = dest.parent() {
            ensure_dir_exists(parent)?;
        }
        let mut temp = transfer_temp_file(dest)?;

        let expected_etag = match &self.backend {
            ClientBackend::Aws(client) => {
                let resp = client
                    .get_object()
                    .bucket(&self.bucket)
                    .key(key)
                    .send()
                    .await
                    .map_err(|e| S3Error::Sdk(e.to_string()))?;

                let etag = resp.e_tag().map(normalize_etag).unwrap_or_default();

                // Transmitir o corpo diretamente para o arquivo temporário sem
                // carregar o objeto inteiro em memória (Requisito 3.5).
                let mut reader = resp.body.into_async_read();
                let mut tmp_file = tokio::fs::File::from_std(
                    temp.reopen().map_err(|e| S3Error::Io(e.to_string()))?,
                );
                tokio::io::copy(&mut reader, &mut tmp_file)
                    .await
                    .map_err(|e| S3Error::Sdk(format!("Erro ao transmitir '{}': {}", key, e)))?;
                tmp_file
                    .flush()
                    .await
                    .map_err(|e| S3Error::Io(e.to_string()))?;
                drop(tmp_file);

                etag
            }
            ClientBackend::Mock(mock) => {
                let (bytes, etag, corrupt) = {
                    let guard = mock.lock().unwrap();
                    let obj = guard
                        .objects
                        .get(key)
                        .ok_or_else(|| S3Error::Sdk(format!("NoSuchKey: {}", key)))?;
                    (
                        obj.bytes.clone(),
                        normalize_etag(&obj.etag),
                        guard.corrupt_downloads,
                    )
                };

                let tmp_file = temp.as_file_mut();
                if corrupt {
                    let mut corrupted = bytes;
                    corrupted.push(0xFF);
                    tmp_file
                        .write_all(&corrupted)
                        .map_err(|e| S3Error::Io(e.to_string()))?;
                } else {
                    tmp_file
                        .write_all(&bytes)
                        .map_err(|e| S3Error::Io(e.to_string()))?;
                }
                tmp_file.flush().map_err(|e| S3Error::Io(e.to_string()))?;
                etag
            }
        };

        // Requisito 3.6 e 3.7: validar integridade via MD5 checksum contra ETag
        let actual_md5 = compute_md5(temp.path())?;
        if !expected_etag.contains('-') && !actual_md5.eq_ignore_ascii_case(&expected_etag) {
            return Err(S3Error::ChecksumMismatch {
                file: key.to_string(),
                expected: expected_etag,
                received: actual_md5,
            });
        }

        let downloaded_len = temp
            .as_file()
            .metadata()
            .map_err(|e| S3Error::Io(e.to_string()))?
            .len();
        self.apply_bandwidth_throttle(downloaded_len).await;
        Ok((temp, expected_etag, actual_md5))
    }

    /// Gera uma URL pré-assinada (Presigned URL) temporária para compartilhamento/download direto do objeto S3
    pub async fn generate_presigned_url(
        &self,
        key: &str,
        expires_in_secs: u64,
    ) -> Result<String, S3Error> {
        let clamped_secs = expires_in_secs.clamp(60, 604_800); // entre 1 min e 7 dias
        match &self.backend {
            ClientBackend::Aws(client) => {
                let presigning_config = aws_sdk_s3::presigning::PresigningConfig::expires_in(
                    std::time::Duration::from_secs(clamped_secs),
                )
                .map_err(|e| S3Error::Sdk(e.to_string()))?;

                let presigned_req = client
                    .get_object()
                    .bucket(&self.bucket)
                    .key(key)
                    .presigned(presigning_config)
                    .await
                    .map_err(|e| S3Error::Sdk(e.to_string()))?;

                Ok(presigned_req.uri().to_string())
            }
            ClientBackend::Mock(_) => Ok(format!(
                "https://{}.s3.amazonaws.com/{}?X-Amz-Expires={}",
                self.bucket, key, clamped_secs
            )),
        }
    }

    /// Lista as versões disponíveis de um objeto específico no bucket S3
    pub async fn list_object_versions(&self, key: &str) -> Result<Vec<S3ObjectVersion>, S3Error> {
        match &self.backend {
            ClientBackend::Aws(client) => {
                let resp = client
                    .list_object_versions()
                    .bucket(&self.bucket)
                    .prefix(key)
                    .send()
                    .await
                    .map_err(|e| S3Error::Sdk(e.to_string()))?;

                let mut versions = Vec::new();
                for v in resp.versions() {
                    if v.key() != Some(key) {
                        continue;
                    }
                    let version_id = v.version_id().unwrap_or("null").to_string();
                    let is_latest = v.is_latest().unwrap_or(false);
                    let size_bytes = v.size().unwrap_or(0).max(0) as u64;
                    let etag = v.e_tag().map(normalize_etag).unwrap_or_default();
                    let last_modified = v
                        .last_modified()
                        .and_then(|dt| {
                            DateTime::<Utc>::from_timestamp(dt.secs(), dt.subsec_nanos())
                        })
                        .unwrap_or_else(Utc::now)
                        .format("%Y-%m-%d %H:%M:%S UTC")
                        .to_string();

                    versions.push(S3ObjectVersion {
                        version_id,
                        is_latest,
                        last_modified,
                        size_bytes,
                        etag,
                    });
                }
                Ok(versions)
            }
            ClientBackend::Mock(mock) => {
                let guard = mock.lock().unwrap();
                if let Some(obj) = guard.objects.get(key) {
                    Ok(vec![S3ObjectVersion {
                        version_id: "v1-latest".to_string(),
                        is_latest: true,
                        last_modified: obj
                            .last_modified
                            .format("%Y-%m-%d %H:%M:%S UTC")
                            .to_string(),
                        size_bytes: obj.bytes.len() as u64,
                        etag: normalize_etag(&obj.etag),
                    }])
                } else {
                    Ok(Vec::new())
                }
            }
        }
    }

    /// Baixa uma versão específica (`version_id`) de um objeto do S3 para o destino local
    pub async fn download_object_version(
        &self,
        key: &str,
        version_id: &str,
        dest: &Path,
    ) -> Result<String, S3Error> {
        if let Some(parent) = dest.parent() {
            if !parent.as_os_str().is_empty() {
                ensure_dir_exists(parent)?;
            }
        }

        match &self.backend {
            ClientBackend::Aws(client) => {
                let mut req = client.get_object().bucket(&self.bucket).key(key);
                if !version_id.is_empty() && version_id != "null" {
                    req = req.version_id(version_id);
                }
                let resp = req.send().await.map_err(|e| S3Error::Sdk(e.to_string()))?;

                let etag = resp.e_tag().map(normalize_etag).unwrap_or_default();
                let bytes = resp
                    .body
                    .collect()
                    .await
                    .map_err(|e| S3Error::Sdk(e.to_string()))?
                    .into_bytes();

                let mut temp = transfer_temp_file(dest)?;
                temp.write_all(&bytes)
                    .map_err(|e| S3Error::Io(e.to_string()))?;
                temp.flush().map_err(|e| S3Error::Io(e.to_string()))?;
                temp.persist(dest).map_err(|e| S3Error::Io(e.to_string()))?;
                Ok(etag)
            }
            ClientBackend::Mock(_) => self.download_file(key, dest).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn incomplete_or_looping_pages_cannot_finish_reconciliation() {
        let mut seen = std::collections::HashSet::new();
        assert!(next_page(None, None, &mut seen).is_err());
        assert!(next_page(Some(true), None, &mut seen).is_err());
        assert!(next_page(Some(true), Some(""), &mut seen).is_err());
        for token in ["a", "b"] {
            assert_eq!(
                next_page(Some(true), Some(token), &mut seen)
                    .unwrap()
                    .as_deref(),
                Some(token)
            );
        }
        assert!(next_page(Some(true), Some("a"), &mut seen).is_err());
        assert!(next_page(Some(false), None, &mut seen).unwrap().is_none());
    }

    fn checkpoint(db: &Database, path: &Path) -> MultipartState {
        fs::write(path, b"original").unwrap();
        let md5 = compute_md5(path).unwrap();
        let state = MultipartState {
            s3_key: "file".into(),
            upload_id: "previous".into(),
            local_path: path.to_string_lossy().into_owned(),
            created_at: Utc::now(),
            source: Some(MultipartSource {
                size: 8,
                modified: fs::metadata(path).unwrap().modified().unwrap(),
                md5: md5.clone(),
            }),
            completed_parts: vec![CompletedPart {
                part_number: 1,
                byte_offset: 0,
                size: 8,
                etag: "remote-part".into(),
                local_md5: md5,
            }],
        };
        db.save_multipart_state(&state).unwrap();
        db.get_multipart_state("file").unwrap().unwrap()
    }

    #[tokio::test]
    async fn conditional_put_rejects_replacement_deletion_and_duplicate_creation() {
        let (client, mock) = S3Client::new_mock("bucket", None);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"first").unwrap();
        let create = UploadGuard::Sync(None);
        assert_eq!(create.if_none_match().as_deref(), Some("*"));
        let (etag, _) = client.put_file("file", &path, create).await.unwrap();
        let update = UploadGuard::Sync(Some(&etag));
        assert_eq!(update.if_match(), Some(format!("\"{etag}\"")));
        fs::write(&path, b"second").unwrap();
        client.put_file("file", &path, update).await.unwrap();
        fs::write(&path, b"stale").unwrap();
        for condition in [create, update] {
            assert!(matches!(
                client.put_file("file", &path, condition).await,
                Err(S3Error::PreconditionFailed)
            ));
        }
        assert_eq!(mock.lock().unwrap().objects["file"].bytes, b"second");
        client.delete_object("file").await.unwrap();
        assert!(matches!(
            client.put_file("file", &path, update).await,
            Err(S3Error::PreconditionFailed)
        ));
        assert!(mock.lock().unwrap().objects.is_empty());
    }

    #[tokio::test]
    async fn concurrent_edit_before_multipart_completion_preserves_remote_and_aborts() {
        let db = Database::new_in_memory().unwrap();
        let (client, mock) = S3Client::new_mock("bucket", Some(db.clone()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"original").unwrap();
        let etag = client.upload_file("file", &path).await.unwrap();
        fs::write(&path, b"local").unwrap();
        let result = client
            .upload_parts(
                "file",
                &path,
                None,
                |_, _| {
                    mock.lock().unwrap().objects.insert(
                        "file".into(),
                        MockObject {
                            bytes: b"remote".to_vec(),
                            etag: compute_md5_bytes(b"remote"),
                            last_modified: Utc::now(),
                        },
                    );
                },
                UploadGuard::Sync(Some(&etag)),
            )
            .await;
        assert!(matches!(result, Err(S3Error::PreconditionFailed)));
        let guard = mock.lock().unwrap();
        assert_eq!(guard.objects["file"].bytes, b"remote");
        assert_eq!(guard.aborted_uploads.len(), 1);
        assert!(guard.multipart_uploads.is_empty());
        assert!(db.get_multipart_state("file").unwrap().is_none());
    }

    #[tokio::test]
    async fn multipart_reuses_verified_parts_and_clears_checkpoint() {
        let db = Database::new_in_memory().unwrap();
        let (client, mock) = S3Client::new_mock("bucket", Some(db.clone()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let state = checkpoint(&db, &path);
        client
            .upload_multipart("file", &path, Some(state))
            .await
            .unwrap();
        let remote = mock.lock().unwrap();
        assert_eq!(remote.multipart_uploads[0].1[0].etag, "remote-part");
        assert!(remote.aborted_uploads.is_empty());
        assert!(db.get_multipart_state("file").unwrap().is_none());
    }

    #[tokio::test]
    async fn multipart_resumes_first_part_and_sends_remaining_bytes() {
        let db = Database::new_in_memory().unwrap();
        let (client, mock) = S3Client::new_mock("bucket", Some(db.clone()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let mut state = checkpoint(&db, &path);
        let mut bytes = vec![1; DEFAULT_PART_SIZE as usize];
        state.completed_parts[0].size = DEFAULT_PART_SIZE;
        state.completed_parts[0].local_md5 = compute_md5_bytes(&bytes);
        bytes.push(2);
        fs::write(&path, &bytes).unwrap();
        state.source = Some(MultipartSource {
            size: bytes.len() as u64,
            modified: fs::metadata(&path).unwrap().modified().unwrap(),
            md5: compute_md5_bytes(&bytes),
        });
        db.save_multipart_state(&state).unwrap();
        let resume = db.get_multipart_state("file").unwrap();
        client
            .upload_multipart("file", &path, resume)
            .await
            .unwrap();
        let remote = mock.lock().unwrap();
        let parts = &remote.multipart_uploads[0].1;
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].etag, "remote-part");
        assert_eq!(parts[1].etag, compute_md5_bytes(&[2]));
        assert_eq!(remote.objects["file"].bytes, bytes);
    }

    #[tokio::test]
    async fn multipart_restarts_on_same_size_edit_even_with_original_timestamp() {
        let db = Database::new_in_memory().unwrap();
        let (client, mock) = S3Client::new_mock("bucket", Some(db.clone()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let state = checkpoint(&db, &path);
        fs::write(&path, b"modified").unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(state.source.as_ref().unwrap().modified)
            .unwrap();
        client
            .upload_multipart("file", &path, Some(state))
            .await
            .unwrap();
        let remote = mock.lock().unwrap();
        assert_eq!(remote.aborted_uploads, ["previous"]);
        assert_eq!(remote.objects["file"].bytes, b"modified");
        assert_ne!(remote.multipart_uploads[0].1[0].etag, "remote-part");
    }

    #[tokio::test]
    async fn multipart_does_not_publish_when_source_changes_during_transfer() {
        let db = Database::new_in_memory().unwrap();
        let (client, mock) = S3Client::new_mock("bucket", Some(db.clone()));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"original").unwrap();
        let result = client
            .upload_multipart_with_progress("file", &path, None, |_, _| {
                fs::write(&path, b"changed").unwrap();
            })
            .await;
        assert!(matches!(result, Err(S3Error::MultipartInvalid(_))));
        assert!(mock.lock().unwrap().objects.is_empty());
        assert!(db.get_multipart_state("file").unwrap().is_none());
    }

    #[test]
    fn multipart_rejects_expired_malformed_and_legacy_checkpoints() {
        let db = Database::new_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let mut state = checkpoint(&db, &path);
        let source = state.source.clone().unwrap();
        let parts = S3Client::compute_parts(8, DEFAULT_PART_SIZE);
        let now = state.created_at;
        assert!(!can_resume(
            &state,
            "file",
            &path,
            &source,
            &parts,
            now + Duration::hours(24)
        ));
        state.completed_parts[0].byte_offset = 1;
        assert!(!can_resume(&state, "file", &path, &source, &parts, now));
        db.connection()
            .lock()
            .unwrap()
            .execute("UPDATE multipart_state SET parts_json = '[]'", [])
            .unwrap();
        let legacy = db.get_multipart_state("file").unwrap().unwrap();
        assert!(!can_resume(&legacy, "file", &path, &source, &parts, now));
    }

    // Feature: amazon-s3-drive, Property 4: Checksum validation correctness
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]
        #[test]
        fn checksum_valid_for_own_md5(bytes in prop::collection::vec(any::<u8>(), 1..=4096)) {
            let etag = compute_md5_bytes(&bytes);
            prop_assert!(validate_checksum_bytes(&bytes, &etag));
        }

        #[test]
        fn checksum_invalid_for_other(
            bytes in prop::collection::vec(any::<u8>(), 1..=4096),
            wrong_etag in "[a-f0-9]{32}"
        ) {
            let real_etag = compute_md5_bytes(&bytes);
            prop_assume!(wrong_etag != real_etag);
            prop_assert!(!validate_checksum_bytes(&bytes, &wrong_etag));
        }
    }

    // Feature: amazon-s3-drive, Property 5: Multipart part sizes
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]
        #[test]
        fn multipart_parts_valid(
            file_size in (MULTIPART_THRESHOLD + 1)..=(10 * 1024 * 1024 * 1024u64),
            part_size in MIN_PART_SIZE..=(100 * 1024 * 1024u64),
        ) {
            let parts = S3Client::compute_parts(file_size, part_size);
            prop_assert!(!parts.is_empty());
            for part in &parts[..parts.len() - 1] {
                prop_assert!(part.size >= MIN_PART_SIZE);
            }
            let total: u64 = parts.iter().map(|p| p.size).sum();
            prop_assert_eq!(total, file_size);
        }
    }

    #[test]
    fn test_requires_multipart_boundary() {
        assert!(!S3Client::requires_multipart(100 * 1024 * 1024));
        assert!(S3Client::requires_multipart(100 * 1024 * 1024 + 1));
    }

    #[test]
    fn test_compute_parts_150mb_with_8mb_parts() {
        let file_size = 150 * 1024 * 1024;
        let part_size = 8 * 1024 * 1024;
        let parts = S3Client::compute_parts(file_size, part_size);

        // 150 / 8 = 18 partes de 8 MB (144 MB) + 1 parte de 6 MB = 19 partes
        assert_eq!(parts.len(), 19);
        for p in &parts[..18] {
            assert_eq!(p.size, 8 * 1024 * 1024);
        }
        assert_eq!(parts[18].size, 6 * 1024 * 1024);
        assert_eq!(parts.iter().map(|p| p.size).sum::<u64>(), file_size);
    }

    #[test]
    fn test_compute_parts_exact_multiple() {
        let file_size = 160 * 1024 * 1024;
        let part_size = 8 * 1024 * 1024;
        let parts = S3Client::compute_parts(file_size, part_size);

        assert_eq!(parts.len(), 20);
        for p in &parts {
            assert_eq!(p.size, part_size);
        }
        assert_eq!(parts.iter().map(|p| p.size).sum::<u64>(), file_size);
    }
}
