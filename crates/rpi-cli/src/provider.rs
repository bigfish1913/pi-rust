//! File, trust and native-extension adapters for the shared model runtime.
use crate::{config, settings};
use rpi_ai::{Api, Model, ThinkingLevel};
use rpi_runtime::provider::RuntimeFactories;
pub use rpi_runtime::provider::{
    authenticated_catalog, available_catalog, ResolveError, ResolvedModel, ANTHROPIC_API_KEY_ENV,
    ANTHROPIC_AUTH_TOKEN_ENV, ANTHROPIC_BASE_URL_ENV, DEFAULT_MODEL_ID, DEFAULT_THINKING_LEVEL,
    NO_API_KEY_HINT, OPENAI_API_KEY_ENV,
};
use std::sync::Arc;

pub(crate) struct CliValues;
impl rpi_runtime::ValueSource for CliValues {
    fn env(&self, name: &str) -> Option<String> {
        std::env::var(name).ok()
    }
    fn command(&self, command: &str, cached: bool) -> Option<String> {
        if cached {
            config::resolve_command(command)
        } else {
            config::resolve_command_uncached(command)
        }
    }
}
pub(crate) fn declaration(
    manifest: &rpi_extensions::ProviderManifest,
) -> rpi_runtime::ProviderDeclaration {
    rpi_runtime::ProviderDeclaration {
        id: manifest.id.clone(),
        models: manifest.models.clone(),
        api_key_env: manifest.api_key_env.clone(),
        requires_auth: manifest.requires_auth,
    }
}
pub(crate) fn runtime_settings(settings: settings::Settings) -> rpi_runtime::RuntimeSettings {
    let timeout = settings.http_idle_timeout_ms();
    rpi_runtime::RuntimeSettings {
        default_provider: settings.default_provider,
        default_model: settings.default_model,
        default_thinking_level: settings.default_thinking_level,
        theme: settings.theme,
        http_idle_timeout_ms: timeout,
    }
}

/// Resolve a qualified selection consistently for RPC and native plugins.
/// Case variants can refer to distinct endpoints. An ambiguous pair must
/// never fall through to a substring match against an unrelated model.
pub(crate) fn qualified_model<'a>(
    catalog: &'a [Model],
    provider: &str,
    id: &str,
) -> Result<Option<&'a Model>, String> {
    let mut matches = catalog.iter().filter(|model| {
        model.id.eq_ignore_ascii_case(id) && model.provider.eq_ignore_ascii_case(provider)
    });
    let first = matches.next();
    if matches.next().is_none() {
        return Ok(first);
    }
    let mut exact = catalog
        .iter()
        .filter(|model| model.provider == provider && model.id == id);
    match (exact.next(), exact.next()) {
        (Some(model), None) => Ok(Some(model)),
        _ => Err(format!("ambiguous model: {provider}/{id}")),
    }
}

/// Credentials always come from the supplied agent home. On reload, the
/// caller supplies the same model definitions used for change detection.
fn resolve_with_factories(
    home: &config::AgentHome,
    models: config::ModelsConfig,
    request: &rpi_runtime::ModelRequest<'_>,
    settings: settings::Settings,
    factories: &RuntimeFactories,
) -> Result<ResolvedModel, ResolveError> {
    rpi_runtime::RuntimeConfig {
        models,
        credentials: home.read_auth()?,
        settings: runtime_settings(settings),
    }
    .resolve(request, factories, &CliValues)
}

/// Resolve against `home` without project settings.
pub fn resolve(
    home: &config::AgentHome,
    cli_provider: Option<&str>,
    cli_model: Option<&str>,
    cli_thinking: Option<ThinkingLevel>,
    cli_api_key: Option<&str>,
    cli_base_url: Option<&str>,
) -> Result<ResolvedModel, ResolveError> {
    let settings = home.settings()?;
    resolve_with_settings(
        home,
        cli_provider,
        cli_model,
        cli_thinking,
        cli_api_key,
        cli_base_url,
        settings,
    )
}

/// Resolve using upstream's global -> trusted-project settings precedence.
#[allow(clippy::too_many_arguments)]
pub fn resolve_for_cwd(
    home: &config::AgentHome,
    cli_provider: Option<&str>,
    cli_model: Option<&str>,
    cli_thinking: Option<ThinkingLevel>,
    cli_api_key: Option<&str>,
    cli_base_url: Option<&str>,
    cwd: &std::path::Path,
    project_trusted: bool,
) -> Result<ResolvedModel, ResolveError> {
    let settings = home.effective_model_settings(cwd, project_trusted)?;
    resolve_with_settings(
        home,
        cli_provider,
        cli_model,
        cli_thinking,
        cli_api_key,
        cli_base_url,
        settings,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_with_settings(
    home: &config::AgentHome,
    cli_provider: Option<&str>,
    cli_model: Option<&str>,
    cli_thinking: Option<ThinkingLevel>,
    cli_api_key: Option<&str>,
    cli_base_url: Option<&str>,
    settings: settings::Settings,
) -> Result<ResolvedModel, ResolveError> {
    resolve_with_factories(
        home,
        home.models_config()?,
        &rpi_runtime::ModelRequest {
            provider: cli_provider,
            model: cli_model,
            thinking: cli_thinking,
            api: None,
            api_key: cli_api_key,
            base_url: cli_base_url,
        },
        settings,
        &RuntimeFactories::default(),
    )
}

pub fn resolve_with_extensions(
    home: &config::AgentHome,
    args: &crate::args::Args,
    cwd: &std::path::Path,
    trusted: bool,
    session: &rpi_extensions::ExtensionSession,
) -> Result<ResolvedModel, ResolveError> {
    resolve_with_extensions_for_api(
        home,
        args,
        cwd,
        trusted,
        session,
        None,
        home.models_config()?,
    )
}

/// Resolve with an optional wire API disambiguator for multi-API provider ids.
pub(crate) fn resolve_with_extensions_for_api(
    home: &config::AgentHome,
    args: &crate::args::Args,
    cwd: &std::path::Path,
    trusted: bool,
    session: &rpi_extensions::ExtensionSession,
    api: Option<&Api>,
    models: config::ModelsConfig,
) -> Result<ResolvedModel, ResolveError> {
    let settings = home.effective_model_settings(cwd, trusted)?;
    resolve_with_factories(
        home,
        models,
        &rpi_runtime::ModelRequest {
            provider: args.provider.as_deref(),
            model: args.model.as_deref(),
            thinking: args.thinking,
            api: api.cloned(),
            api_key: args.api_key.as_deref(),
            base_url: args.base_url.as_deref(),
        },
        settings,
        &factories_from_session(session),
    )
}

fn factories_from_session(session: &rpi_extensions::ExtensionSession) -> RuntimeFactories {
    let mut factories = RuntimeFactories::default();
    if let Some(refresher) = crate::auth::PackageOAuthRefresher::new(session) {
        factories.set_oauth_refresher(Arc::new(refresher));
    }
    if session.snapshot().is_some() {
        for manifest in manifests_from_session(session) {
            factories.declare(declaration(&manifest));
        }
        for (provider, api) in rpi_extensions::PluggableProvider::from_session_with_apis(
            session,
            tokio::runtime::Handle::current(),
        ) {
            factories.register(provider, api);
        }
    }
    factories
}
pub fn catalog_all(home: &config::AgentHome) -> Result<Vec<Model>, config::ConfigError> {
    catalog_with_manifests(home, &[])
}
// Resolve ordered fallback names against the host environment each time a
// catalog is built. The credential resolver still owns precedence and values.
fn select_env_name(names: &[String], values: &dyn rpi_runtime::ValueSource) -> Option<String> {
    names
        .iter()
        .find(|name| values.env(name).is_some_and(|v| !v.trim().is_empty()))
        .or_else(|| names.first())
        .cloned()
}

pub fn manifests_from_snapshot(
    snapshot: &rpi_extensions::RegistrySnapshot,
) -> Vec<rpi_extensions::ProviderManifest> {
    let mut seen = std::collections::BTreeSet::new();
    snapshot
        .providers()
        .iter()
        .filter_map(|provider| {
            seen.insert(provider.provider_id.as_str())
                .then(|| snapshot.effective_provider_manifest(&provider.provider_id))
                .flatten()
                .map(|mut manifest| {
                    let names = snapshot.provider_env_names(&manifest.id);
                    if names.len() > 1 {
                        manifest.api_key_env = select_env_name(names, &CliValues);
                    }
                    manifest
                })
        })
        .collect()
}

pub fn manifests_from_session(
    session: &rpi_extensions::ExtensionSession,
) -> Vec<rpi_extensions::ProviderManifest> {
    session
        .snapshot()
        .map_or_else(Vec::new, manifests_from_snapshot)
}

pub fn catalog_with_manifests(
    home: &config::AgentHome,
    manifests: &[rpi_extensions::ProviderManifest],
) -> Result<Vec<Model>, config::ConfigError> {
    catalog_with_diagnostics(home, manifests).map(|(models, _)| models)
}
pub(crate) fn catalog_with_diagnostics(
    home: &config::AgentHome,
    manifests: &[rpi_extensions::ProviderManifest],
) -> Result<(Vec<Model>, Vec<String>), config::ConfigError> {
    let declarations: Vec<_> = manifests.iter().map(declaration).collect();
    Ok(rpi_runtime::provider::catalog_with_diagnostics(
        home.models_config()?,
        &declarations,
        &CliValues,
    ))
}

#[cfg(test)]
mod tests;
