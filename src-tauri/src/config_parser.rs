use crate::language::tr;
use crate::models::{AppConfig, ConfigError, ValidationError};
use regex::Regex;
use std::fs;
use std::path::{Path, PathBuf};

pub(crate) fn s3_endpoint_error() -> &'static str {
    tr("Use an HTTPS S3 endpoint. HTTP is allowed only for loopback IP addresses such as 127.0.0.1.", "Use um endpoint S3 HTTPS. HTTP só é permitido para endereços IP de loopback, como 127.0.0.1.")
}

pub(crate) fn parse_s3_endpoint(endpoint: Option<&str>) -> Result<Option<reqwest::Url>, ()> {
    let Some(endpoint) = endpoint.map(str::trim).filter(|url| !url.is_empty()) else {
        return Ok(None);
    };
    let url = reqwest::Url::parse(endpoint).map_err(|_| ())?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(());
    }
    let loopback = url
        .host_str()
        .and_then(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .ok()
        })
        .is_some_and(|ip| ip.is_loopback());
    match url.scheme() {
        "https" => Ok(Some(url)),
        "http" if loopback => Ok(Some(url)),
        _ => Err(()),
    }
}

#[derive(Debug, Clone)]
pub struct ConfigParser {
    path: PathBuf,
}

impl ConfigParser {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_location() -> Self {
        let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
        Self {
            path: base.join("amazon-s3-drive").join("config.json"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    pub fn load(&self) -> Result<AppConfig, ConfigError> {
        let bytes = fs::read(&self.path).map_err(|e| ConfigError::Io(e.to_string()))?;
        let content =
            String::from_utf8(bytes).map_err(|e| ConfigError::InvalidUtf8(e.to_string()))?;
        let mut config: AppConfig = serde_json::from_str(&content)
            .map_err(|e| ConfigError::MalformedJson(e.to_string()))?;
        // Requisito 10.4: notificações de erro sempre habilitadas
        config.notifications.error_enabled = true;
        Ok(config)
    }

    pub fn save(&self, config: &AppConfig) -> Result<(), ConfigError> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| ConfigError::Io(e.to_string()))?;
            }
        }
        let mut normalized = config.clone();
        normalized.notifications.error_enabled = true;
        let json = serde_json::to_string_pretty(&normalized)
            .map_err(|e| ConfigError::MalformedJson(e.to_string()))?;
        fs::write(&self.path, json.as_bytes()).map_err(|e| ConfigError::Io(e.to_string()))?;
        Ok(())
    }

    pub fn create_empty(&self) -> Result<(), ConfigError> {
        let empty = AppConfig::default();
        self.save(&empty)
    }

    pub fn validate(config: &AppConfig) -> Result<(), Vec<ValidationError>> {
        let mut errors = Vec::new();

        let bucket_trimmed = config.bucket_name.trim();
        if bucket_trimmed.is_empty() {
            errors.push(ValidationError {
                field: "bucket_name".to_string(),
                reason: tr(
                    "The S3 bucket name is required.",
                    "O nome do bucket S3 é obrigatório.",
                )
                .to_string(),
            });
        } else {
            let bucket_re = Regex::new(r"^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$").unwrap();
            if !bucket_re.is_match(bucket_trimmed) {
                errors.push(ValidationError {
                    field: "bucket_name".to_string(),
                    reason: tr("Invalid S3 bucket name. Use 3 to 63 lowercase letters, numbers, periods, or hyphens.", "Nome de bucket S3 inválido (deve ter 3 a 63 caracteres minúsculos, números, pontos ou hífens).").to_string(),
                });
            }
        }

        if config.local_path.trim().is_empty() {
            errors.push(ValidationError {
                field: "local_path".to_string(),
                reason: tr(
                    "The local folder path is required.",
                    "O caminho da pasta local é obrigatório.",
                )
                .to_string(),
            });
        }

        let region_trimmed = config.aws_region.trim();
        let has_custom_endpoint = config
            .endpoint_url
            .as_ref()
            .map(|u| !u.trim().is_empty())
            .unwrap_or(false);

        if region_trimmed.is_empty() {
            errors.push(ValidationError {
                field: "aws_region".to_string(),
                reason: tr("The AWS region is required.", "A região AWS é obrigatória.")
                    .to_string(),
            });
        } else if !has_custom_endpoint || region_trimmed != "auto" {
            let region_re = Regex::new(r"^[a-z]{2}-[a-z]+-\d$").unwrap();
            if !region_re.is_match(region_trimmed) {
                errors.push(ValidationError {
                    field: "aws_region".to_string(),
                    reason: tr(
                        "Invalid AWS region format (e.g. us-east-1, sa-east-1).",
                        "Formato de região AWS inválido (ex: us-east-1, sa-east-1).",
                    )
                    .to_string(),
                });
            }
        }

        if parse_s3_endpoint(config.endpoint_url.as_deref()).is_err() {
            errors.push(ValidationError {
                field: "endpoint_url".to_string(),
                reason: s3_endpoint_error().into(),
            });
        }

        if config.sync_interval_secs == 0 || config.sync_interval_secs > 60 {
            errors.push(ValidationError {
                field: "sync_interval_secs".to_string(),
                reason: tr(
                    "The sync interval must be between 1 and 60 seconds.",
                    "O intervalo de sincronização deve estar entre 1 e 60 segundos.",
                )
                .to_string(),
            });
        }

        // Requisito 9.6: validar sintaxe glob dos padrões de exclusão
        for pattern in &config.exclusion_patterns {
            if let Err(e) = glob::Pattern::new(pattern) {
                errors.push(ValidationError {
                    field: "exclusion_patterns".to_string(),
                    reason: crate::language::localized_format!(
                        "Invalid glob pattern '{}': {}",
                        "Padrão glob inválido '{}': {}",
                        pattern,
                        e
                    ),
                });
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::NotificationSettings;
    use proptest::prelude::*;
    use tempfile::tempdir;

    fn arb_notification_settings() -> impl Strategy<Value = NotificationSettings> {
        (any::<bool>(), any::<bool>(), any::<bool>()).prop_map(
            |(sync_complete_enabled, conflict_enabled, error_enabled)| NotificationSettings {
                sync_complete_enabled,
                conflict_enabled,
                error_enabled,
            },
        )
    }

    pub fn arb_app_config() -> impl Strategy<Value = AppConfig> {
        (
            "[a-z0-9]{3,20}",
            "[a-zA-Z0-9_/\\\\:-]{1,40}",
            prop::option::of("[a-zA-Z0-9/_-]{1,20}"),
            "(us|sa|eu|ap)-(east|west|south|north|central)-[1-9]",
            1u64..=60u64,
            prop::collection::vec("(\\*\\.[a-z]{2,4}|\\.[a-zA-Z0-9_]+|[a-z]+\\*)", 0..=8),
            arb_notification_settings(),
            any::<bool>(),
        )
            .prop_map(
                |(
                    bucket_name,
                    local_path,
                    s3_prefix,
                    aws_region,
                    sync_interval_secs,
                    exclusion_patterns,
                    notifications,
                    use_iam_role,
                )| {
                    AppConfig {
                        connection_id: None,
                        bucket_name,
                        local_path,
                        s3_prefix,
                        aws_region,
                        sync_interval_secs,
                        exclusion_patterns,
                        notifications,
                        use_iam_role,
                        endpoint_url: None,
                        force_path_style: false,
                        max_concurrent_transfers: 4,
                        storage_class: "STANDARD".to_string(),
                        server_side_encryption: false,
                        bandwidth_limit_kbps: 0,
                        launch_on_startup: false,
                        close_to_tray: true,
                        sync_direction: "Bidirectional".to_string(),
                    }
                },
            )
    }

    // Feature: amazon-s3-drive, Property 1: Config serialization round-trip
    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100))]
        #[test]
        fn config_roundtrip(config in arb_app_config()) {
            let json = serde_json::to_string(&config).unwrap();
            let restored: AppConfig = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(config, restored);
        }
    }

    #[test]
    fn test_missing_close_to_tray_defaults_to_enabled() {
        let mut json = serde_json::to_value(AppConfig::default()).unwrap();
        json.as_object_mut().unwrap().remove("close_to_tray");
        let restored: AppConfig = serde_json::from_value(json).unwrap();
        assert!(restored.close_to_tray);
    }

    #[test]
    fn test_create_empty_generates_file_with_required_fields() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("amazon-s3-drive").join("config.json");
        let parser = ConfigParser::new(cfg_path.clone());

        parser.create_empty().unwrap();
        assert!(cfg_path.exists());

        let raw = fs::read_to_string(&cfg_path).unwrap();
        assert!(raw.contains("\"bucket_name\""));
        assert!(raw.contains("\"local_path\""));
        assert!(raw.contains("\"aws_region\""));
        assert!(raw.contains("\"sync_interval_secs\""));
        assert!(raw.contains("\"exclusion_patterns\""));
        assert!(raw.contains("\"notifications\""));

        let loaded = parser.load().unwrap();
        assert_eq!(loaded, AppConfig::default());
    }

    #[test]
    fn test_load_returns_malformed_json_error() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        fs::write(&cfg_path, b"{invalid}").unwrap();

        let parser = ConfigParser::new(cfg_path);
        let err = parser.load().unwrap_err();
        match err {
            ConfigError::MalformedJson(msg) => assert!(!msg.is_empty()),
            other => panic!("Expected MalformedJson, got {:?}", other),
        }
    }

    #[test]
    fn test_load_returns_invalid_utf8_error() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("config.json");
        // Sequência de bytes inválida em UTF-8
        fs::write(&cfg_path, &[0xff, 0xfe, 0xfd]).unwrap();

        let parser = ConfigParser::new(cfg_path);
        let err = parser.load().unwrap_err();
        match err {
            ConfigError::InvalidUtf8(msg) => assert!(!msg.is_empty()),
            other => panic!("Expected InvalidUtf8, got {:?}", other),
        }
    }

    #[test]
    fn accepts_https_and_only_literal_loopback_over_http() {
        for url in [
            "https://s3.example.com",
            "http://127.0.0.1:9000",
            "http://[::1]:9000",
        ] {
            assert!(parse_s3_endpoint(Some(url)).is_ok());
        }
        for url in [
            "http://s3.example.com",
            "http://192.168.1.2:9000",
            "http://localhost:9000",
            "https://name@s3.example.com",
            "https://s3.example.com/?query=1",
        ] {
            assert!(parse_s3_endpoint(Some(url)).is_err());
        }
    }

    #[test]
    fn test_validate_invalid_glob_pattern() {
        let config = AppConfig {
            connection_id: None,
            bucket_name: "my-valid-bucket".to_string(),
            local_path: "/tmp/s3drive".to_string(),
            s3_prefix: None,
            aws_region: "us-east-1".to_string(),
            sync_interval_secs: 60,
            exclusion_patterns: vec!["[unclosed".to_string()],
            notifications: NotificationSettings::default(),
            use_iam_role: false,
            endpoint_url: None,
            force_path_style: false,
            max_concurrent_transfers: 4,
            storage_class: "STANDARD".to_string(),
            server_side_encryption: false,
            bandwidth_limit_kbps: 0,
            launch_on_startup: false,
            close_to_tray: true,
            sync_direction: "Bidirectional".to_string(),
        };
        let errs = ConfigParser::validate(&config).unwrap_err();
        assert!(errs.iter().any(|e| e.field == "exclusion_patterns"));
    }
}
