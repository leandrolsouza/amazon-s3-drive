use crate::{
    account_switch,
    credentials_manager::CredentialsManager,
    db::Database,
    language::tr,
    models::{AppConfig, AwsCredentials},
    AppState,
};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use tauri::State;

pub(crate) const LEGACY: &str = "legacy";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct AwsConnection {
    pub id: String,
    pub name: String,
    pub aws_account_id: Option<String>,
    pub aws_region: String,
    pub use_iam_role: bool,
    pub endpoint_url: Option<String>,
    pub force_path_style: bool,
}

#[derive(Deserialize)]
pub struct ConnectionInput {
    pub id: Option<String>,
    pub name: String,
    pub creds: AwsCredentials,
    pub endpoint_url: Option<String>,
    pub force_path_style: bool,
}

pub(crate) fn initialize(
    db: &Database,
    config: &AppConfig,
    root: &std::path::Path,
) -> Result<(), String> {
    let account = std::fs::read(root.join("aws-account.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<String>(&bytes).ok())
        .filter(|id| id.len() == 12 && id.bytes().all(|c| c.is_ascii_digit()));
    let connection = AwsConnection {
        id: LEGACY.into(),
        name: tr("Existing connection", "Conexão existente").into(),
        aws_account_id: account,
        aws_region: config.aws_region.clone(),
        use_iam_role: config.use_iam_role,
        endpoint_url: config.endpoint_url.clone(),
        force_path_style: config.force_path_style,
    };
    let conn = db.connection();
    let conn = conn.lock().unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS aws_connections (id TEXT PRIMARY KEY, metadata TEXT NOT NULL);",
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT OR IGNORE INTO aws_connections (id, metadata) VALUES (?1, ?2)",
        params![
            LEGACY,
            serde_json::to_string(&connection).map_err(|e| e.to_string())?
        ],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn get(db: &Database, id: &str) -> Result<AwsConnection, String> {
    let json: Option<String> = db
        .connection()
        .lock()
        .unwrap()
        .query_row(
            "SELECT metadata FROM aws_connections WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    serde_json::from_str(
        &json.ok_or_else(|| tr("Connection not found.", "Conexão não encontrada.").to_string())?,
    )
    .map_err(|e| e.to_string())
}

pub(crate) fn put(db: &Database, connection: &AwsConnection) -> Result<(), String> {
    db.connection().lock().unwrap().execute(
        "INSERT INTO aws_connections (id, metadata) VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET metadata = excluded.metadata",
        params![connection.id, serde_json::to_string(connection).map_err(|e| e.to_string())?])
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub(crate) fn apply(db: &Database, config: &mut AppConfig, id: Option<&str>) -> Result<(), String> {
    let connection = get(db, id.unwrap_or(LEGACY))?;
    config.connection_id = (connection.id != LEGACY).then_some(connection.id);
    config.use_iam_role = connection.use_iam_role;
    config.endpoint_url = connection.endpoint_url;
    config.force_path_style = connection.force_path_style;
    Ok(())
}

#[tauri::command]
pub fn list_aws_connections(state: State<'_, AppState>) -> Result<Vec<AwsConnection>, String> {
    let connection = state.db.connection();
    let conn = connection.lock().unwrap();
    let mut query = conn
        .prepare("SELECT metadata FROM aws_connections ORDER BY rowid")
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    rows.map(|row| {
        serde_json::from_str(&row.map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    })
    .collect()
}

fn wrong_account() -> String {
    tr(
        "These keys belong to another AWS account. Add a new connection instead.",
        "Essas chaves pertencem a outra conta AWS. Adicione uma nova conexão.",
    )
    .into()
}

fn check_identity(known: Option<&str>, next: &str, configured: bool) -> Result<(), String> {
    if known.is_none() && configured {
        return Err(tr("Could not verify the previous AWS account. Add a new connection to preserve existing syncs.",
            "Não foi possível verificar a conta AWS anterior. Adicione uma nova conexão para preservar as sincronizações existentes.").into());
    }
    if known.is_some_and(|id| id != next) {
        return Err(wrong_account());
    }
    Ok(())
}

pub(crate) async fn verify_update(
    previous: &AwsConnection,
    creds: &AwsCredentials,
    configured: bool,
) -> Result<Option<String>, String> {
    if previous
        .endpoint_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty())
    {
        return Ok(None);
    }
    let next = account_switch::identity(creds).await?;
    let known = if let Some(id) = &previous.aws_account_id {
        Some(id.clone())
    } else if previous.use_iam_role {
        account_switch::identity(&AwsCredentials {
            use_iam_role: true,
            region: previous.aws_region.clone(),
            access_key_id: String::new(),
            secret_access_key: String::new(),
            session_token: None,
        })
        .await
        .ok()
    } else {
        match CredentialsManager::for_connection(Some(&previous.id))
            .load()
            .map_err(|e| e.to_string())?
        {
            Some(old) => account_switch::identity(&old).await.ok(),
            None => None,
        }
    };
    check_identity(known.as_deref(), &next, configured)?;
    Ok(Some(next))
}

#[tauri::command]
pub async fn save_aws_connection(
    input: ConnectionInput,
    state: State<'_, AppState>,
) -> Result<AwsConnection, String> {
    CredentialsManager::validate_format(&input.creds).map_err(|errors| {
        errors
            .into_iter()
            .map(|e| e.reason)
            .collect::<Vec<_>>()
            .join(" ")
    })?;
    let name = input.name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return Err(tr(
            "Enter a connection name (up to 80 characters).",
            "Informe um nome para a conexão (até 80 caracteres).",
        )
        .into());
    }
    let endpoint = input
        .endpoint_url
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty());
    crate::config_parser::parse_s3_endpoint(endpoint.as_deref())
        .map_err(|_| crate::config_parser::s3_endpoint_error().to_string())?;
    // Match lock ordering used by the updater and credential configuration.
    let _site = state.site_publication.lock().await;
    let _primary = state.primary_lifecycle.lock().await;
    let _catalog = state.buckets.lifecycle.write().await;
    let primary = state.config_parser.load().map_err(|e| e.to_string())?;
    let previous = input
        .id
        .as_deref()
        .map(|id| get(&state.db, id))
        .transpose()?;
    if let Some(previous) = &previous {
        if previous.endpoint_url != endpoint
            || previous.use_iam_role != input.creds.use_iam_role
            || previous.force_path_style != input.force_path_style
        {
            return Err(tr(
                "Add a new connection to change its endpoint or authentication mode.",
                "Adicione uma nova conexão para mudar o endpoint ou o modo de autenticação.",
            )
            .into());
        }
    }
    let account = if let Some(previous) = &previous {
        let configured = (primary.connection_id.as_deref().unwrap_or(LEGACY) == previous.id
            && !primary.bucket_name.is_empty())
            || state.buckets.uses_connection(&previous.id)?;
        verify_update(previous, &input.creds, configured).await?
    } else if endpoint.is_none() {
        Some(account_switch::identity(&input.creds).await?)
    } else {
        None
    };
    let connection = AwsConnection {
        id: previous
            .as_ref()
            .map(|c| c.id.clone())
            .unwrap_or_else(|| format!("{:032x}", rand::random::<u128>())),
        name: name.into(),
        aws_account_id: account,
        aws_region: input.creds.region.clone(),
        use_iam_role: input.creds.use_iam_role,
        endpoint_url: endpoint,
        force_path_style: input.force_path_style,
    };
    if previous.is_some() {
        if primary.connection_id.as_deref().unwrap_or(LEGACY) == connection.id {
            state.sync_engine.stop().await.map_err(|e| e.to_string())?;
            state.sync_engine.invalidate_s3_client();
        }
        state.buckets.pause_connection(&connection.id).await?;
    }
    let credentials = CredentialsManager::for_connection(Some(&connection.id));
    credentials.store(&input.creds).map_err(|e| e.to_string())?;
    if let Err(error) = put(&state.db, &connection) {
        if previous.is_none() {
            let _ = credentials.delete();
        }
        return Err(error);
    }
    Ok(connection)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replacing_keys_cannot_reassign_existing_syncs_to_another_account() {
        assert!(check_identity(Some("111111111111"), "111111111111", true).is_ok());
        assert!(check_identity(Some("111111111111"), "222222222222", true).is_err());
        assert!(check_identity(None, "222222222222", true).is_err());
        assert!(check_identity(None, "222222222222", false).is_ok());
    }

    #[test]
    fn fingerprints_preserve_existing_history_and_isolate_new_connections() {
        let mut config = AppConfig::default();
        let original = crate::sync_engine::config_fingerprint(&config);
        config.connection_id = Some(LEGACY.into());
        assert_eq!(crate::sync_engine::config_fingerprint(&config), original);
        config.connection_id = Some("personal".into());
        let personal = crate::sync_engine::config_fingerprint(&config);
        config.connection_id = Some("work".into());
        assert_ne!(personal, crate::sync_engine::config_fingerprint(&config));
        assert_ne!(personal, original);
    }
    #[test]
    fn migration_is_idempotent_and_preserves_legacy_state() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new_in_memory().unwrap();
        let config = AppConfig {
            aws_region: "sa-east-1".into(),
            use_iam_role: true,
            ..Default::default()
        };
        initialize(&db, &config, dir.path()).unwrap();
        let mut connection = get(&db, LEGACY).unwrap();
        connection.name = "My account".into();
        put(&db, &connection).unwrap();
        initialize(&db, &AppConfig::default(), dir.path()).unwrap();
        assert_eq!(get(&db, LEGACY).unwrap(), connection);
        let mut sync = AppConfig::default();
        apply(&db, &mut sync, Some(LEGACY)).unwrap();
        assert!(sync.use_iam_role);
        assert!(sync.connection_id.is_none());
    }

    #[test]
    fn connection_selection_does_not_change_other_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new_in_memory().unwrap();
        initialize(&db, &AppConfig::default(), dir.path()).unwrap();
        let original = get(&db, LEGACY).unwrap();
        let other = AwsConnection {
            id: "second".into(),
            name: "Second".into(),
            use_iam_role: true,
            ..original.clone()
        };
        put(&db, &other).unwrap();
        let mut config = AppConfig::default();
        apply(&db, &mut config, Some("second")).unwrap();
        assert_eq!(config.connection_id.as_deref(), Some("second"));
        assert!(config.use_iam_role);
        assert_eq!(get(&db, LEGACY).unwrap(), original);
        assert!(apply(&db, &mut config, Some("missing")).is_err());
    }
}
