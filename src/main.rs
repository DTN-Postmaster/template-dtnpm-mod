use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser;
use dtnpm_core::cla_manager::ClaManager;
use dtnpm_core::config::{HamConfig, WebConfig};
use dtnpm_core::internal_storage::InternalStorage;
use dtnpm_core::log_buffer::LogBuffer;
use dtnpm_core::routing::RouteManager;
use dtnpm_core::secure_fs::{
    DEFAULT_MAX_TOKEN_FILE_BYTES, open_regular_nofollow, resolve_cli_token, warn_if_permissive_mode,
};
use dtnpm_core::security::{DirectionalKeyStore, VerifyPolicy};
use dtnpm_core::{BpaClient, ExposeSecret, GrpcBpaClient, SecretString, ServiceTracker};
use dtnpm_web_core::{
    ModuleContext, WebBundleInjector, WebModule, register_modules, start_web_server,
};
use hardy_bpa::bpa::BpaRegistration;
use hardy_bpa::cla::ClaInit;
use template_dtnpm_mod::TemplateModule;
use tracing::{info, warn};

#[derive(Debug, Parser)]
#[command(
    name = "template-dtnpm-mod",
    about = "Standalone DTN Extension WebModule daemon"
)]
struct Args {
    /// Hardy BPA gRPC endpoint
    #[arg(long, default_value = "http://127.0.0.1:50051")]
    bpa_grpc: String,

    /// Web HTTP listen address
    #[arg(long, default_value = "127.0.0.1:8082")]
    listen: SocketAddr,

    /// Local DTN node EID
    #[arg(long, default_value = "dtn://local/")]
    node_id: String,

    /// Optional radio callsign
    #[arg(long)]
    callsign: Option<String>,

    /// Optional SQLite data directory (uses in-memory DB if omitted)
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Optional Bearer authentication token for protected gRPC BPA endpoints (deprecated for security: prefer --token-file)
    #[arg(long, env = "DTN_HDY_TOKEN")]
    token: Option<SecretString>,

    /// Path to a file containing the Bearer authentication token for protected gRPC BPA endpoints
    #[arg(long, env = "DTN_HDY_TOKEN_FILE")]
    token_file: Option<PathBuf>,

    /// Optional Unix Domain Socket path for connecting to a protected local BPA
    #[arg(long, env = "DTN_HDY_SOCKET")]
    socket: Option<String>,

    /// Path to an RFC 9172 BPSec directional keystore TOML file
    #[arg(long, env = "DTN_HDY_KEYSTORE")]
    keystore: Option<PathBuf>,

    /// Explicit opt-in flag to allow unauthenticated or unsigned bundles (violates RFC 9172 strict profile)
    #[arg(
        long,
        env = "DTN_HDY_ALLOW_UNAUTHENTICATED_BPS",
        default_value = "false"
    )]
    allow_unauthenticated_bps_opt_in: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();

    if args.allow_unauthenticated_bps_opt_in {
        warn!(
            "SECURITY RISK: --allow-unauthenticated-bps-opt-in is enabled! Bundles without valid BPSec signatures will be processed."
        );
    }

    let keystore = Arc::new(build_keystore(
        args.keystore.as_deref(),
        args.allow_unauthenticated_bps_opt_in,
    )?);
    info!(
        policy = ?keystore.get_policy(),
        keystore = ?args.keystore,
        "Initialized BPSec directional keystore"
    );

    let mut config = HamConfig::default();
    config.node_id = args.node_id;
    config.callsign = args.callsign;
    config.web = Some(WebConfig {
        address: args.listen,
        static_dir: dtnpm_core::config::default_web_static_dir(),
        ..Default::default()
    });
    if let Some(dir) = args.data_dir {
        config.storage.in_memory = false;
        config.storage.data_dir = Some(dir);
    } else {
        config.storage.in_memory = true;
    }
    config.normalize();

    let internal_storage = if config.storage.in_memory {
        InternalStorage::new_in_memory_with_quota(config.application.quota.max_storage)?
    } else {
        InternalStorage::new_disk_with_quota(
            config
                .storage
                .data_dir
                .as_deref()
                .unwrap_or_else(|| Path::new(".")),
            config.application.quota.max_storage,
        )?
    };

    let auth_token = resolve_token(args.token, args.token_file.as_deref())?;
    let grpc_bpa = Arc::new(GrpcBpaClient::with_auth(
        args.bpa_grpc,
        auth_token.as_ref().map(ExposeSecret::expose_secret),
        args.socket.as_deref(),
    ));
    let bpa_reg: Arc<dyn BpaRegistration> = grpc_bpa.clone().as_registration();
    let bpa: Arc<dyn BpaClient> = grpc_bpa;
    let service_tracker = ServiceTracker::new(bpa_reg.clone());
    let injector = WebBundleInjector::new();
    let _ = bpa_reg
        .register_cla(
            "web-injector-template".to_string(),
            Arc::new(injector.clone()),
            None,
            ClaInit::default(),
        )
        .await;

    let modules: Vec<Arc<dyn WebModule>> = vec![Arc::new(TemplateModule::new())];
    let ctx = ModuleContext::new(
        Arc::new(config),
        bpa,
        injector,
        service_tracker,
        internal_storage,
        ClaManager::new(),
        Arc::new(RouteManager::new(Vec::new(), None)),
        LogBuffer::new(250),
        keystore,
    )
    .with_capabilities(&modules);

    register_modules(&ctx, &modules).await?;
    let _web_handle = start_web_server(ctx, modules, args.listen).await?;

    info!(
        "Template WebModule running on {}. Press Ctrl+C to terminate.",
        args.listen
    );
    tokio::signal::ctrl_c().await?;
    info!("Shutting down Template WebModule...");
    Ok(())
}

fn build_keystore(
    keystore_path: Option<&Path>,
    allow_unauthenticated_bps_opt_in: bool,
) -> anyhow::Result<DirectionalKeyStore> {
    let keystore = match keystore_path {
        Some(path) => {
            if path.as_os_str().is_empty() {
                anyhow::bail!("Keystore path cannot be empty");
            }
            let load_path = if path.parent() == Some(Path::new("")) {
                Path::new(".").join(path)
            } else {
                path.to_path_buf()
            };
            if std::fs::symlink_metadata(&load_path).is_ok() {
                let _ = open_regular_nofollow(&load_path).map_err(|e| {
                    anyhow::anyhow!("Failed to open keystore '{}': {e}", path.display())
                })?;
                warn_if_permissive_mode(&load_path, "Keystore file");
            }
            DirectionalKeyStore::load_or_init(&load_path)
                .map_err(|e| anyhow::anyhow!("Failed to load keystore '{}': {e}", path.display()))?
        }
        None => DirectionalKeyStore::empty(),
    };

    let target_policy = if allow_unauthenticated_bps_opt_in {
        VerifyPolicy::Warn
    } else {
        VerifyPolicy::Strict
    };

    if keystore.get_policy() != target_policy {
        keystore.set_policy(target_policy).map_err(|e| {
            anyhow::anyhow!("Failed to apply BPSec verification policy {target_policy:?}: {e}")
        })?;
    }

    Ok(keystore)
}

fn resolve_token(
    token: Option<SecretString>,
    token_file: Option<&Path>,
) -> anyhow::Result<Option<SecretString>> {
    resolve_cli_token(token, token_file, DEFAULT_MAX_TOKEN_FILE_BYTES)
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use dtnpm_core::ExposeSecret;
    use dtnpm_core::security::{Direction, DirectionalKeyStore, VerifyPolicy};

    use super::{Args, build_keystore, resolve_token};

    #[test]
    fn resolve_token_reads_and_trims_file() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("token");
        std::fs::write(&path, "  super-secret-token\n")?;
        let resolved = resolve_token(None, Some(&path))?;
        assert_eq!(
            resolved.as_ref().map(ExposeSecret::expose_secret),
            Some("super-secret-token")
        );
        let dbg_tok = format!("{resolved:?}");
        assert!(!dbg_tok.contains("super-secret-token"));
        assert!(dbg_tok.contains("REDACTED"));
        Ok(())
    }

    #[test]
    fn resolve_token_rejects_empty_missing_oversized_and_symlink_file() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let empty = dir.path().join("empty");
        std::fs::write(&empty, "   \n")?;
        assert!(resolve_token(None, Some(&empty)).is_err());

        let missing = dir.path().join("missing");
        assert!(resolve_token(None, Some(&missing)).is_err());

        let oversized = dir.path().join("oversized");
        std::fs::write(&oversized, "x".repeat(4097))?;
        assert!(resolve_token(None, Some(&oversized)).is_err());

        #[cfg(unix)]
        {
            let real = dir.path().join("real.token");
            let link = dir.path().join("link.token");
            std::fs::write(&real, "valid-token\n")?;
            std::os::unix::fs::symlink(&real, &link)?;
            assert!(resolve_token(None, Some(&link)).is_err());
        }

        Ok(())
    }

    #[test]
    fn args_debug_redacts_token_and_keystore_rejects_symlink() -> anyhow::Result<()> {
        let secret = "mod-secret-bearer-token-54321";
        let args = Args::try_parse_from(["template-dtnpm-mod", "--token", secret])?;
        let dbg = format!("{args:?}");
        assert!(!dbg.contains(secret));
        assert!(dbg.contains("REDACTED"));

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir()?;
            let real = dir.path().join("keystore.toml");
            let link = dir.path().join("keystore-link.toml");
            let _seed = DirectionalKeyStore::load_or_init(&real)?;
            std::os::unix::fs::symlink(&real, &link)?;
            assert!(build_keystore(Some(&link), false).is_err());
        }

        Ok(())
    }

    #[test]
    fn build_keystore_defaults_to_strict_policy() -> anyhow::Result<()> {
        let keystore = build_keystore(None, false)?;
        assert_eq!(keystore.get_policy(), VerifyPolicy::Strict);
        Ok(())
    }

    #[test]
    fn build_keystore_opt_in_sets_warn_policy() -> anyhow::Result<()> {
        let keystore = build_keystore(None, true)?;
        assert_eq!(keystore.get_policy(), VerifyPolicy::Warn);
        Ok(())
    }

    #[test]
    fn build_keystore_from_file_preserves_keys_and_enforces_strict_by_default() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("keystore.toml");

        // Pre-populate a keystore file persisted with Warn policy and an inbound key
        let seed = DirectionalKeyStore::load_or_init(&path)?;
        seed.set_policy(VerifyPolicy::Warn)?;
        let secret = b"template_mod_inbound_key_32bytes".to_vec();
        seed.add_key(
            Direction::Inbound,
            "dtn://peer/*".to_string(),
            secret.clone(),
            Some("Peer Inbound".to_string()),
        )?;

        // Default (opt-in = false) preserves keys and enforces Strict
        let strict_store = build_keystore(Some(&path), false)?;
        assert_eq!(strict_store.get_policy(), VerifyPolicy::Strict);
        let key = strict_store
            .find_inbound_key("dtn://peer/template")
            .ok_or_else(|| anyhow::anyhow!("expected persisted inbound key to be loaded"))?;
        assert_eq!(key.secret, secret);
        assert_eq!(key.label.as_deref(), Some("Peer Inbound"));

        // Explicit opt-in (opt-in = true) preserves keys and switches to Warn
        let warn_store = build_keystore(Some(&path), true)?;
        assert_eq!(warn_store.get_policy(), VerifyPolicy::Warn);
        let warn_key = warn_store
            .find_inbound_key("dtn://peer/template")
            .ok_or_else(|| anyhow::anyhow!("expected persisted inbound key to remain loaded"))?;
        assert_eq!(warn_key.secret, secret);

        // Even a persisted Ignore policy is overridden back to Strict by default
        warn_store.set_policy(VerifyPolicy::Ignore)?;
        let re_enforced = build_keystore(Some(&path), false)?;
        assert_eq!(re_enforced.get_policy(), VerifyPolicy::Strict);
        assert!(
            re_enforced
                .find_inbound_key("dtn://peer/template")
                .is_some()
        );

        Ok(())
    }

    #[test]
    fn build_keystore_rejects_empty_path_and_invalid_toml() -> anyhow::Result<()> {
        assert!(build_keystore(Some(std::path::Path::new("")), false).is_err());

        let dir = tempfile::tempdir()?;
        let bad_path = dir.path().join("corrupt.toml");
        std::fs::write(&bad_path, "not valid = [toml")?;
        assert!(build_keystore(Some(&bad_path), false).is_err());
        Ok(())
    }

    #[test]
    fn cli_args_wire_keystore_and_strict_default() -> anyhow::Result<()> {
        let args = Args::try_parse_from([
            "template-dtnpm-mod",
            "--keystore",
            "/etc/dtnpm/keystore.toml",
        ])?;
        assert_eq!(
            args.keystore.as_deref(),
            Some(std::path::Path::new("/etc/dtnpm/keystore.toml"))
        );
        assert!(!args.allow_unauthenticated_bps_opt_in);

        let opt_in_args = Args::try_parse_from([
            "template-dtnpm-mod",
            "--keystore",
            "/etc/dtnpm/keystore.toml",
            "--allow-unauthenticated-bps-opt-in",
        ])?;
        assert!(opt_in_args.allow_unauthenticated_bps_opt_in);
        Ok(())
    }
}
