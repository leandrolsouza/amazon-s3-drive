use crate::{
    language::tr,
    models::{AwsCredentials, CredentialsSaveResult},
    AppState,
};
use aws_credential_types::Credentials;

pub(crate) async fn identity(creds: &AwsCredentials) -> Result<String, String> {
    let mut loader = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(creds.region.clone()));
    if !creds.use_iam_role {
        loader = loader.credentials_provider(Credentials::new(
            creds.access_key_id.clone(),
            creds.secret_access_key.clone(),
            creds.session_token.clone(),
            None,
            "account-verification",
        ));
    }
    let config = loader.load().await;
    let response = aws_sdk_sts::Client::new(&config)
        .get_caller_identity()
        .send()
        .await
        .map_err(|_| {
            tr(
                "Could not verify the AWS account. Check your credentials and connection.",
                "Não foi possível verificar a conta AWS. Confira as credenciais e a conexão.",
            )
            .to_string()
        })?;
    response
        .account()
        .filter(|id| id.len() == 12 && id.bytes().all(|c| c.is_ascii_digit()))
        .map(str::to_owned)
        .ok_or_else(|| "Invalid AWS account identity".to_string())
}

pub(crate) async fn save(
    creds: AwsCredentials,
    state: &AppState,
) -> Result<CredentialsSaveResult, String> {
    let _site = state.site_publication.lock().await;
    let _primary = state.primary_lifecycle.lock().await;
    let _catalog = state.buckets.lifecycle.write().await;
    let config = state.config_parser.load().map_err(|e| e.to_string())?;
    let id = config
        .connection_id
        .as_deref()
        .unwrap_or(crate::connections::LEGACY);
    let mut connection = crate::connections::get(&state.db, id)?;
    let configured = !config.bucket_name.is_empty() || state.buckets.uses_connection(id)?;
    if configured && connection.use_iam_role != creds.use_iam_role {
        return Err(tr(
            "Add a new connection to change its authentication mode.",
            "Adicione uma nova conexão para mudar o modo de autenticação.",
        )
        .into());
    }
    connection.endpoint_url = config.endpoint_url.clone();
    connection.use_iam_role = config.use_iam_role;
    connection.aws_account_id =
        crate::connections::verify_update(&connection, &creds, configured).await?;
    state.sync_engine.stop().await.map_err(|e| e.to_string())?;
    state.sync_engine.invalidate_s3_client();
    state.buckets.pause_connection(id).await?;
    crate::credentials_manager::CredentialsManager::for_connection(Some(id))
        .store(&creds)
        .map_err(|e| e.to_string())?;
    connection.aws_region = creds.region;
    crate::connections::put(&state.db, &connection)?;
    Ok(CredentialsSaveResult {
        account_changed: false,
        config,
    })
}
