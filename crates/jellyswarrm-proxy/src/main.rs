use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post, MethodRouter},
    Router,
};

use axum_messages::MessagesManagerLayer;
use percent_encoding::percent_decode_str;
use rust_embed::RustEmbed;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use std::{net::SocketAddr, str::FromStr};
use std::{sync::Arc, time::Duration};
use tokio::task::AbortHandle;
use tower::ServiceBuilder;
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tower_sessions::cookie::Key;
use tower_sessions_sqlx_store::SqliteStore;
use tracing::{debug, error, info, trace, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

use axum_login::{
    tower_sessions::{ExpiredDeletion, Expiry, SessionManagerLayer},
    AuthManagerLayerBuilder,
};

mod config;
#[cfg(debug_assertions)]
mod debug_initialization;
mod encryption;
mod extractors;
mod federated_users;
mod handlers;
mod health;
mod legacy_server_identity;
mod mapping_auth;
mod media_catalog;
mod media_identity;
mod media_storage_service;
mod models;
mod plugin_discovery;
mod plugin_service;
mod processors;
mod proxy_headers;
mod request_preprocessing;
mod server_id;
mod server_storage;
mod server_url;
mod session_storage;
mod sessions;
mod ui;
mod url_helper;
mod user_authorization_service;
mod user_id;
mod virtual_library_service;

use federated_users::FederatedUserService;
use handlers::syncplay::SyncPlayService;
use legacy_server_identity::canonicalize_legacy_server_identity;
use media_storage_service::MediaStorageService;
use server_storage::{Server, ServerStorageService};
use user_authorization_service::UserAuthorizationService;
use virtual_library_service::VirtualLibraryService;

use crate::{
    config::{AppConfig, MIGRATOR},
    handlers::common::set_json_body,
    handlers::quick_connect::{self, QuickConnectStorage},
    processors::{
        request_analyzer::{PlaybackSessionAction, RequestAnalyzer},
        request_processor::{RequestProcessingContext, RequestProcessor},
        response_processor::{
            ResponseProcessingContext, ResponseProcessingProfile, ResponseProcessor,
        },
        url_processor::UrlProcessor,
    },
    proxy_headers::is_hop_by_hop_header,
    request_preprocessing::body_to_json,
    ui::Backend,
};
use crate::{
    config::{MediaStreamingMode, DATA_DIR},
    encryption::Password,
    request_preprocessing::preprocess_request,
    session_storage::SessionStorage,
    ui::ui_routes,
};
use jellyswarrm_macros::lowercase_routes;

#[derive(Clone)]
pub struct AppState {
    pub reqwest_client: reqwest::Client,
    pub streaming_reqwest_client: reqwest::Client,
    pub user_authorization: Arc<UserAuthorizationService>,
    pub server_storage: Arc<ServerStorageService>,
    pub media_storage: Arc<MediaStorageService>,
    pub virtual_library_service: Arc<VirtualLibraryService>,
    pub play_sessions: Arc<SessionStorage>,
    pub config: Arc<tokio::sync::RwLock<AppConfig>>,
    pub processors: Arc<ProxyProcessors>,
    pub quick_connect: QuickConnectStorage,
    pub federated_users: Arc<FederatedUserService>,
    pub syncplay: Arc<SyncPlayService>,
    pub client_sessions: Arc<sessions::ClientSessionService>,
}

impl AppState {
    pub fn new(
        reqwest_client: reqwest::Client,
        streaming_reqwest_client: reqwest::Client,
        data_context: DataContext,
        proxy_processors: ProxyProcessors,
        quick_connect: QuickConnectStorage,
    ) -> Self {
        // Create temporary state to initialize FederatedUserService
        // This is a bit circular but FederatedUserService needs parts of AppState
        // We can construct it manually here since we have all components
        let federated_users = Arc::new(FederatedUserService::new_from_components(
            data_context.server_storage.clone(),
            data_context.user_authorization.clone(),
            data_context.config.clone(),
        ));

        let transport = sessions::transport::ConnectionHub::default();
        Self {
            reqwest_client,
            streaming_reqwest_client,
            user_authorization: data_context.user_authorization,
            server_storage: data_context.server_storage,
            media_storage: data_context.media_storage,
            virtual_library_service: data_context.virtual_library_service,
            play_sessions: data_context.play_sessions,
            config: data_context.config,
            processors: Arc::new(proxy_processors),
            quick_connect,
            federated_users,
            syncplay: Arc::new(SyncPlayService::with_transport(transport.clone())),
            client_sessions: Arc::new(sessions::ClientSessionService::new(transport)),
        }
    }

    pub async fn get_ui_route(&self) -> String {
        let config = self.config.read().await;
        if let Some(prefix) = &config.url_prefix {
            format!("{}/{}", prefix, config.ui_route)
        } else {
            config.ui_route.to_string()
        }
    }

    pub async fn get_url_prefix(&self) -> Option<String> {
        let config = self.config.read().await;
        config.url_prefix.as_ref().map(|prefix| prefix.to_string())
    }

    pub async fn get_admin_password(&self) -> Password {
        let config = self.config.read().await;
        config.password.clone()
    }

    pub async fn can_change_item_names(&self) -> bool {
        let config = self.config.read().await;
        config.include_server_name_in_media
    }

    pub async fn remove_prefix_from_path<'a>(&self, path: &'a str) -> &'a str {
        let config = self.config.read().await;
        if let Some(prefix) = &config.url_prefix {
            path.trim_start_matches(&format!("/{}", prefix))
        } else {
            path
        }
    }

    pub async fn get_media_streaming_mode(&self) -> MediaStreamingMode {
        let config = self.config.read().await;
        config.media_streaming_mode
    }

    pub async fn auto_create_users_on_login(&self) -> bool {
        let config = self.config.read().await;
        config.auto_create_users_on_login
    }

    pub async fn merge_libraries_enabled(&self) -> bool {
        self.config.read().await.merge_libraries
    }

    pub async fn deduplicate_media_enabled(&self) -> bool {
        self.config.read().await.deduplicate_media
    }

    pub async fn process_response_json(
        &self,
        payload: &mut serde_json::Value,
        server: &Server,
        profile: ResponseProcessingProfile,
        should_change_name: bool,
        proxy_api_key: Option<&str>,
    ) -> Result<bool, StatusCode> {
        let context = ResponseProcessingContext {
            server: server.clone(),
            proxy_server_id: self.config.read().await.server_id.clone(),
            proxy_api_key: proxy_api_key.map(str::to_string),
            profile,
            should_change_name,
            can_change_item_names: self.can_change_item_names().await,
            media_id_object_keys: processors::response_processor::media_id_object_keys(
                &self.media_storage,
                payload,
                server,
            )
            .await,
        };

        let modified = self
            .processors
            .process_response_json(payload, &context)
            .await?;
        if profile != ResponseProcessingProfile::Disabled {
            if let Some(token) = proxy_api_key {
                self.client_sessions
                    .cache_media_response(token, payload)
                    .await;
            }
        }
        Ok(modified)
    }
}

#[derive(Clone)]
/// Struct holding shared services and configuration
pub struct DataContext {
    pub user_authorization: Arc<UserAuthorizationService>,
    pub server_storage: Arc<ServerStorageService>,
    pub media_storage: Arc<MediaStorageService>,
    pub virtual_library_service: Arc<VirtualLibraryService>,
    pub play_sessions: Arc<SessionStorage>,
    pub config: Arc<tokio::sync::RwLock<AppConfig>>,
}

pub struct ProxyProcessors {
    pub request_processor: RequestProcessor,
    pub request_analyzer: RequestAnalyzer,
    pub response_processor: ResponseProcessor,
    pub url_processor: UrlProcessor,
}

impl ProxyProcessors {
    pub fn new(data_context: DataContext) -> Self {
        Self {
            request_processor: RequestProcessor::new(data_context.clone()),
            request_analyzer: RequestAnalyzer::new(data_context.clone()),
            response_processor: ResponseProcessor::new(data_context.clone()),
            url_processor: UrlProcessor::new(data_context),
        }
    }

    pub async fn process_request_body(
        &self,
        request: &mut reqwest::Request,
        context: &RequestProcessingContext,
        request_url: &url::Url,
    ) -> Result<(), (StatusCode, String)> {
        let Some(mut json_value) = body_to_json(request) else {
            return Ok(());
        };

        let response = processors::process_json(&mut json_value, &self.request_processor, context)
            .await
            .map_err(|e| {
                error!("Failed to process JSON body: {}", e);
                (
                    StatusCode::BAD_REQUEST,
                    client_request_error(&e).to_string(),
                )
            })?;

        if response.was_modified {
            debug!("Modified JSON body for request to {}", request_url);
            set_json_body(request, &response.data)
                .map_err(|status| (status, "Failed to serialize request".to_string()))?;
        }

        Ok(())
    }

    pub async fn process_response_json(
        &self,
        payload: &mut serde_json::Value,
        context: &ResponseProcessingContext,
    ) -> Result<bool, StatusCode> {
        let permissions_modified =
            if context.profile == ResponseProcessingProfile::PlaylistPermissions {
                self.response_processor
                    .remap_playlist_users(payload, &context.server)
                    .await
                    .map_err(|error| {
                        use processors::response_processor::PlaylistResponseError;
                        error!("Failed to process playlist sharing response: {error}");
                        match error {
                            PlaylistResponseError::IncompleteSharing => StatusCode::CONFLICT,
                            PlaylistResponseError::InvalidSharing => StatusCode::BAD_GATEWAY,
                            PlaylistResponseError::Database(_) => StatusCode::INTERNAL_SERVER_ERROR,
                        }
                    })?
            } else {
                false
            };
        let processed = processors::process_json(payload, &self.response_processor, context)
            .await
            .map_err(|e| {
                error!("Failed to process response JSON: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            })?;

        Ok(permissions_modified || processed.was_modified)
    }
}

#[derive(RustEmbed)]
#[folder = "static/"]
struct Asset;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize file logging

    let file_appender = tracing_appender::rolling::daily(DATA_DIR.join("logs"), "jellyswarm.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

    // Create an environment filter with configurable log level
    // Defaults to "jellyswarrm_proxy=info" but can be overridden with RUST_LOG env var
    // Examples:
    //   RUST_LOG=debug                           - Enable debug for all modules
    //   RUST_LOG=jellyswarrm_proxy=debug         - Enable debug for this app only
    //   RUST_LOG=jellyswarrm_proxy=trace,tower=info - Debug this app, info for tower
    let default_filter = "jellyswarrm_proxy=info,jellyfin_api=info";
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));

    tracing_subscriber::registry()
        .with(env_filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(non_blocking)
                .with_ansi(false),
        )
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stdout))
        .init();

    let loaded_config = crate::config::load_config()?;
    info!("Loaded configuration: {:?}", loaded_config);

    // Resolve database path inside DATA_DIR
    let db_path = DATA_DIR.join("jellyswarrm.db");
    let db_url = format!("sqlite://{}", db_path.to_string_lossy());
    let options = SqliteConnectOptions::from_str(&db_url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(30));

    let pool = SqlitePoolOptions::new()
        .after_connect(|connection, _| {
            Box::pin(async move {
                sqlx::query("PRAGMA wal_autocheckpoint = 1000;")
                    .execute(connection)
                    .await?;
                Ok(())
            })
        })
        .connect_with(options)
        .await?;

    canonicalize_legacy_server_identity(&pool)
        .await
        .unwrap_or_else(|e| {
            error!(
                "Failed to canonicalize legacy server identity data: {:#}",
                e
            );
            std::process::exit(1);
        });

    MIGRATOR.run(&pool).await.unwrap_or_else(|e| {
        error!("Failed to run database migrations: {}", e);
        std::process::exit(1);
    });

    // Create reqwest client for regular API traffic.
    let reqwest_client = reqwest::Client::builder()
        .user_agent(concat!(
            "Jellyswarrm API Client/",
            env!("CARGO_PKG_VERSION")
        ))
        .timeout(Duration::from_secs(loaded_config.timeout))
        .build()
        .unwrap_or_else(|e| {
            error!("Failed to create reqwest client: {}", e);
            std::process::exit(1);
        });

    // Create a dedicated client for proxied media streams.
    // Avoid a global request timeout on long-lived responses and disable automatic
    // response decompression so we forward bytes as-is with less CPU overhead.
    let streaming_reqwest_client = reqwest::Client::builder()
        .user_agent(concat!(
            "Jellyswarrm API Client/",
            env!("CARGO_PKG_VERSION")
        ))
        .connect_timeout(Duration::from_secs(loaded_config.timeout))
        .tcp_nodelay(true)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .build()
        .unwrap_or_else(|e| {
            error!("Failed to create streaming reqwest client: {}", e);
            std::process::exit(1);
        });

    // Initialize user authorization service
    let mapping_key =
        crate::encryption::MappingEncryptionKey::from_session_key(&loaded_config.session_key)?;
    let mut user_authorization = UserAuthorizationService::with_mapping_key(
        pool.clone(),
        mapping_key,
        (&loaded_config.password).into(),
    );
    user_authorization
        .enable_session_encryption(&loaded_config.session_key)
        .await?;

    // Initialize server storage service
    let server_storage = ServerStorageService::new(pool.clone());
    server_storage.start_health_check_loop(loaded_config.server_background_check_interval_secs);

    // Initialize media storage service
    let media_storage = MediaStorageService::new(pool.clone());

    let virtual_library_service =
        VirtualLibraryService::new(pool.clone(), server_storage.clone(), media_storage.clone());

    #[cfg(debug_assertions)]
    let mut debug_server_ids = Vec::with_capacity(loaded_config.preconfigured_servers.len());

    if !loaded_config.preconfigured_servers.is_empty() {
        info!(
            "Configuring {} preconfigured servers from config",
            loaded_config.preconfigured_servers.len()
        );
        for server in &loaded_config.preconfigured_servers {
            match server_storage
                .upsert_preconfigured_server(
                    &server.name,
                    &server.url,
                    server.priority,
                    server.media_streaming_mode,
                )
                .await
            {
                Ok(_server_id) => {
                    info!(
                        "  Configured server: {} ({}) with priority {}",
                        server.name, server.url, server.priority
                    );
                    #[cfg(debug_assertions)]
                    debug_server_ids.push(_server_id);
                }
                Err(e) => {
                    error!(
                        "  Failed to configure server {} ({}): {}",
                        server.name, server.url, e
                    );
                }
            }
        }
    }

    #[cfg(debug_assertions)]
    if let Some(debug_user) = &loaded_config.debug_user {
        let mapping_count = debug_initialization::initialize_debug_user(
            debug_user,
            &debug_server_ids,
            &user_authorization,
            &server_storage,
        )
        .await?;
        info!(
            "Configured debug user '{}' with {} server mappings",
            debug_user.username, mapping_count
        );
    }

    match server_storage.list_servers().await {
        Ok(servers) => {
            if servers.is_empty() {
                warn!("No servers found, configure them via the UI.");
            } else {
                info!("Found {} configured servers", servers.len());
                for server in &servers {
                    info!(
                        "  {} ({}): priority {}",
                        server.name, server.url, server.priority,
                    );
                }
            }
        }
        Err(e) => {
            error!("Failed to check existing servers: {}", e);
        }
    }

    let data_context = DataContext {
        user_authorization: Arc::new(user_authorization.clone()),
        server_storage: Arc::new(server_storage.clone()),
        media_storage: Arc::new(media_storage.clone()),
        virtual_library_service: Arc::new(virtual_library_service),
        play_sessions: Arc::new(SessionStorage::new()),
        config: Arc::new(tokio::sync::RwLock::new(loaded_config.clone())),
    };

    let proxy_processors = ProxyProcessors::new(data_context.clone());

    let app_state = AppState::new(
        reqwest_client,
        streaming_reqwest_client,
        data_context,
        proxy_processors,
        quick_connect::QuickConnectStorage::new(),
    );

    quick_connect::QuickConnectStorage::start_cleanup_task(app_state.quick_connect.clone());

    // Learn which plugin surfaces the pinned client actually serves, so a plugin the shipped
    // policy has never heard of works without hand-editing that policy. Spawned rather than
    // awaited: it reaches out over the network, and a pinned host that is not up yet must delay
    // nothing. Such a pass simply finds nothing, and the Plugins page can run another.
    tokio::task::spawn({
        let state = app_state.clone();
        async move {
            plugin_discovery::discover_and_enable_assets(&state).await;
        }
    });

    let session_store = SqliteStore::new(pool.clone());
    session_store.migrate().await?;

    let deletion_task = tokio::task::spawn(
        session_store
            .clone()
            .continuously_delete_expired(tokio::time::Duration::from_secs(60)),
    );

    let key = Key::from(loaded_config.session_key.as_slice());

    let session_layer = SessionManagerLayer::new(session_store)
        .with_secure(false)
        .with_same_site(tower_sessions::cookie::SameSite::Lax)
        .with_expiry(Expiry::OnInactivity(time::Duration::days(1))) // 24 hour
        .with_signed(key);

    let backend = Backend::new(
        app_state.config.clone(),
        app_state.user_authorization.clone(),
    );
    let auth_layer = AuthManagerLayerBuilder::new(backend, session_layer).build();

    let ui_route = loaded_config.ui_route.to_string();

    let app = lowercase_routes! {
        Router::new()
            .merge(sessions::router())
            // UI Management routes
            .nest(&format!("/{ui_route}"), ui_routes())
            .route("/", get(index_handler))
            .route(
                "/QuickConnect/Enabled",
                get(handlers::quick_connect::handle_quick_connect_enabled),
            )
            .route(
                "/QuickConnect/Initiate",
                post(handlers::quick_connect::handle_quick_connect_initiate),
            )
            .route(
                "/QuickConnect/Connect",
                get(handlers::quick_connect::handle_quick_connect_connect),
            )
            .route(
                "/QuickConnect/Authorize",
                post(handlers::quick_connect::handle_quick_connect_authorize),
            )
            .route(
                "/Branding/Configuration",
                get(handlers::branding::handle_branding),
            )
            .route("/websocket", get(sessions::websocket))
            .route("/socket", get(sessions::websocket))
            .route("/GetUtcTime", get(handlers::syncplay::get_utc_time))
            .route(
                "/Auth/Keys",
                get(handlers::auth_keys::list_api_keys)
                    .post(handlers::auth_keys::create_api_key),
            )
            .nest(
                "/SyncPlay",
                Router::new()
                    .route("/New", post(handlers::syncplay::create_group))
                    .route("/Join", post(handlers::syncplay::join_group))
                    .route("/Leave", post(handlers::syncplay::leave_group))
                    .route("/List", get(handlers::syncplay::list_groups))
                    .route("/{id}", get(handlers::syncplay::get_group))
                    .route("/SetNewQueue", post(handlers::syncplay::set_new_queue))
                    .route("/SetPlaylistItem", post(handlers::syncplay::set_playlist_item))
                    .route(
                        "/RemoveFromPlaylist",
                        post(handlers::syncplay::remove_from_playlist),
                    )
                    .route(
                        "/MovePlaylistItem",
                        post(handlers::syncplay::move_playlist_item),
                    )
                    .route("/Queue", post(handlers::syncplay::queue_items))
                    .route("/Unpause", post(handlers::syncplay::unpause))
                    .route("/Pause", post(handlers::syncplay::pause))
                    .route("/Stop", post(handlers::syncplay::stop))
                    .route("/Seek", post(handlers::syncplay::seek))
                    .route("/Buffering", post(handlers::syncplay::buffering))
                    .route("/Ready", post(handlers::syncplay::ready))
                    .route("/SetIgnoreWait", post(handlers::syncplay::set_ignore_wait))
                    .route("/NextItem", post(handlers::syncplay::next_item))
                    .route("/PreviousItem", post(handlers::syncplay::previous_item))
                    .route("/SetRepeatMode", post(handlers::syncplay::set_repeat_mode))
                    .route("/SetShuffleMode", post(handlers::syncplay::set_shuffle_mode))
                    .route("/Ping", post(handlers::syncplay::ping)),
            )
            // User authentication and profile routes
            .nest(
                "/Users",
                Router::new()
                    .route(
                        "/AuthenticateByName",
                        post(handlers::users::handle_authenticate_by_name),
                    )
                    .route(
                        "/AuthenticateWithQuickConnect",
                        post(handlers::quick_connect::handle_authenticate_with_quick_connect),
                    )
                    .route("/Public", get(handlers::users::handle_public))
                    .route("/Me", get(handlers::users::handle_get_me))
                    .route("/{user_id}", get(handlers::users::handle_get_user_by_id))
                    .route(
                        "/{user_id}/Views",
                        get(handlers::federated::get_items_from_all_servers),
                    )
                    .route(
                        "/{user_id}/Items",
                        get(handlers::federated::get_items_from_all_servers_if_not_restricted),
                    )
                    .route(
                        "/{user_id}/Items/Resume",
                        get(handlers::federated::get_items_from_all_servers),
                    )
                    .route(
                        "/{user_id}/Items/Latest",
                        get(handlers::federated::get_items_from_all_servers_if_not_restricted),
                    )
                    .route("/{user_id}/Items/{item_id}", get(handlers::items::get_item))
                    .route(
                        "/{user_id}/Items/{item_id}/SpecialFeatures",
                        get(handlers::items::get_items_list),
                    ),
            )
            .route(
                "/UserViews",
                get(handlers::federated::get_items_from_all_servers),
            )
            .route(
                "/Library/MediaFolders",
                get(handlers::federated::get_media_folders),
            )
            // Newer Jellyfin SDKs (e.g. jellyfin-sdk-kotlin, used by the Android TV
            // client) request Continue Watching from /UserItems/Resume instead of the
            // legacy /Users/{userId}/Items/Resume. Federate it the same way so resume
            // items merge across all servers; otherwise it falls through to the
            // single-server proxy fallback and only one backend's items appear.
            .route(
                "/UserItems/Resume",
                get(handlers::federated::get_items_from_all_servers),
            )
            // System info routes
            .nest(
                "/System",
                Router::new()
                    .route("/Info", get(handlers::system::info))
                    .route("/Info/Public", get(handlers::system::info_public)),
            )
            // Item routes (non-user specific)
            .nest(
                "/Items",
                Router::new()
                    .route(
                        "/",
                        get(handlers::federated::get_items_from_all_servers_if_not_restricted),
                    )
                    .route(
                        "/Suggestions",
                        get(handlers::federated::get_items_from_all_servers_if_not_restricted),
                    )
                    .route(
                        "/Latest",
                        get(handlers::federated::get_items_from_all_servers_if_not_restricted),
                    )
                    .route("/{item_id}", item_detail_routes())
                    .route("/{item_id}/Similar", get(handlers::items::get_items))
                    .route("/{item_id}/LocalTrailers", get(handlers::items::get_items))
                    .route(
                        "/{item_id}/SpecialFeatures",
                        get(handlers::items::get_items),
                    )
                    .route(
                        "/{item_id}/PlaybackInfo",
                        post(handlers::items::post_playback_info),
                    ),
            )
            .route("/MediaSegments/{item_id}", get(handlers::items::get_items))
            // Show-specific routes
            .nest(
                "/Shows",
                Router::new()
                    .route(
                        "/{item_id}/Seasons",
                        get(handlers::federated::get_show_children_from_all_servers),
                    )
                    .route(
                        "/{item_id}/Episodes",
                        get(handlers::federated::get_show_children_from_all_servers),
                    )
                    .route(
                        "/NextUp",
                        get(handlers::federated::get_items_from_all_servers_if_not_restricted),
                    ),
            )
            .nest(
                "/LiveTv",
                Router::new()
                    .route(
                        "/Channels",
                        get(handlers::federated::get_items_from_all_servers),
                    )
                    .route("/Channels/{item_id}", get(handlers::items::get_item))
                    .route(
                        "/Programs",
                        get(handlers::federated::get_live_tv_programs),
                    )
                    .route(
                        "/Programs/Recommended",
                        get(handlers::federated::get_items_from_all_servers),
                    )
                    .route("/Programs/{item_id}", get(handlers::items::get_item))
                    .route(
                        "/Recordings",
                        get(handlers::federated::get_items_from_all_servers),
                    )
                    .route(
                        "/Recordings/Folders",
                        get(handlers::federated::get_items_from_all_servers),
                    )
                    .route("/Recordings/{item_id}", get(handlers::items::get_item))
                    .route(
                        "/LiveRecordings/{recordingId}/stream",
                        get(handlers::videos::get_stream),
                    )
                    .route(
                        "/LiveStreamFiles/{streamId}/stream.{container}",
                        get(handlers::videos::get_stream),
                    ),
            )
            // Video streaming routes
            .nest(
                "/Videos",
                Router::new()
                    .route("/{stream_id}/Trickplay/{*path}", get(proxy_handler))
                    .route("/{item_id}/stream", get(handlers::videos::get_stream))
                    .route("/{item_id}/stream.mkv", get(handlers::videos::get_stream))
                    .route("/{item_id}/stream.mp4", get(handlers::videos::get_stream))
                    .route("/{item_id}/stream.mov", get(handlers::videos::get_stream))
                    .route(
                        "/{stream_id}/{*path}",
                        get(handlers::videos::get_video_resource),
                    ),
            )
            // Audio streaming routes
            .nest(
                "/Audio",
                Router::new()
                    .route("/{item_id}/universal", get(handlers::videos::get_stream))
                    .route("/{item_id}/stream", get(handlers::videos::get_stream))
                    .route(
                        "/{item_id}/stream.{container}",
                        get(handlers::videos::get_stream),
                    )
                    .route(
                        "/{item_id}/master.m3u8",
                        get(handlers::videos::get_video_resource),
                    )
                    .route(
                        "/{item_id}/main.m3u8",
                        get(handlers::videos::get_video_resource),
                    )
                    .route(
                        "/{item_id}/live.m3u8",
                        get(handlers::videos::get_video_resource),
                    )
                    .route(
                        "/{item_id}/hls1/{*path}",
                        get(handlers::videos::get_video_resource),
                    ),
            )
            // Persons
            .nest(
                "/Persons",
                Router::new().route("/", get(handlers::federated::get_items_from_all_servers)),
            )
            // Artists
            .nest(
                "/Artists",
                Router::new().route("/", get(handlers::federated::get_items_from_all_servers)),
            )
            // Home Screen Sections data. Registered ahead of the catch-all so section rows are
            // merged across servers instead of being answered by whichever single server
            // resolves, and ahead of the pinned asset routes below, which deliberately cover the
            // plugin's script and stylesheet only.
            .route(
                "/HomeScreen/Section/{sectiontype}",
                get(handlers::home_screen::get_home_screen_section),
            )
            // The client application, pinned to one origin. Merged ahead of the catch-all so
            // asset requests never reach the per-request server resolution that lets one page
            // load draw its index.html and its chunks from two different servers. With no pinned
            // host these defer back to the catch-all. All three patterns are already lowercase,
            // so merging them rather than listing them here costs nothing.
            .merge(web_client_routes(any(
                handlers::web_client::web_client_handler,
            )))
            // Plugin asset surfaces are not registered here. They are decided from
            // `plugin_asset_prefixes` in the catch-all, so the configured list governs them and a
            // new plugin surface needs no route and no rebuild; see
            // `handlers::web_client::plugin_asset_host`.
            //
            // The tab list is the exception, because it is a policy decision rather than an asset:
            // it decides whose tabs a browser sees, so it is answered here instead of being
            // relayed to one host.
            // Registered from the handler's own list, so the spelling the plugin asks for
            // cannot drift away from the one that is routed. Axum matches byte for byte; the
            // plugin's ASP.NET controller does not.
            .merge(custom_tabs_routes())
            .route("/{*path}", any(proxy_handler))
            .fallback(proxy_handler)
            .layer(
                ServiceBuilder::new()
                    .layer(TraceLayer::new_for_http())
                    .layer(CorsLayer::permissive()),
            )
            .layer(MessagesManagerLayer)
            .layer(middleware::from_fn_with_state(
                app_state.clone(),
                enforce_read_only_api_keys,
            ))
            .layer(auth_layer)
            .layer(middleware::from_fn(sessions::refresh_device_cookie))
            .with_state(app_state)
    }
    .route("/GetUTCTime", get(handlers::syncplay::get_utc_time));

    // Create socket address
    let addr = match format!("{}:{}", loaded_config.host, loaded_config.port).parse::<SocketAddr>()
    {
        Ok(addr) => addr,
        Err(e) => {
            error!(
                "Invalid address {}:{}: {}",
                loaded_config.host, loaded_config.port, e
            );
            std::process::exit(1);
        }
    };

    let app = if let Some(url_prefix) = loaded_config.url_prefix {
        let url_prefix = url_prefix.to_string();
        info!("Using URL prefix: {}", url_prefix);

        info!("Starting reverse proxy on http://{}/{}", addr, url_prefix);
        info!(
            "UI Management routes available at: http://{}/{}/{}",
            addr,
            url_prefix,
            ui_route.trim_start_matches('/')
        );

        Router::new()
            .nest(&format!("/{}", url_prefix), app)
            .fallback(
                // Redirect any request outside the prefixed subtree into the prefixed route,
                // preserving the original path. e.g. /foo/bar -> /{url_prefix}/foo/bar
                // capture url_prefix by value
                {
                    let prefix = url_prefix.clone();
                    move |req: Request| {
                        let prefix = prefix.clone();
                        async move {
                            let orig = req.uri().path().trim_end_matches("/");
                            let prefix_slash = format!("/{}", prefix);
                            let target = if orig.starts_with(&prefix_slash) {
                                // already has prefix - avoid double-appending
                                orig
                            } else {
                                &format!("{prefix_slash}{orig}")
                            };
                            axum::response::Redirect::temporary(target).into_response()
                        }
                    }
                },
            )
    } else {
        info!("No URL prefix configured, using root path");
        info!("Starting reverse proxy on http://{}", addr);
        info!(
            "UI Management routes available at: http://{}/{}",
            addr, ui_route
        );
        app
    };

    // Keep monitoring outside the URL prefix and authentication/session middleware.
    let app = app.merge(health::router(pool));

    // Start the server
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(e) => {
            error!("Failed to bind to {}: {}", addr, e);
            std::process::exit(1);
        }
    };

    axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(shutdown_signal(deletion_task.abort_handle()))
        .await?;

    deletion_task.await??;
    Ok(())
}

async fn enforce_read_only_api_keys(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if matches!(*request.method(), Method::GET | Method::HEAD) {
        return next.run(request).await;
    }

    let identity = match request_preprocessing::resolve_request_identity_from_headers_uri(
        request.headers(),
        request.uri(),
        &state,
    )
    .await
    {
        Ok(identity) => identity,
        Err(error) => {
            error!("Failed to enforce API key access: {error}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let Some(token) = identity.auth.as_ref().and_then(|auth| auth.token_ref()) else {
        return next.run(request).await;
    };

    match state.user_authorization.is_read_only_api_key(token).await {
        Ok(true) => StatusCode::FORBIDDEN.into_response(),
        Ok(false) => next.run(request).await,
        Err(error) => {
            error!("Failed to check API key access: {error}");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

async fn index_handler(
    State(state): State<AppState>,
    _req: Request,
) -> Result<Response<Body>, StatusCode> {
    let servers = state.server_storage.list_servers().await.map_err(|e| {
        error!("Failed to list servers: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    if servers.is_empty() {
        // No servers configured, redirect to UI management
        Ok(Response::builder()
            .status(StatusCode::TEMPORARY_REDIRECT)
            .header("Location", "/ui")
            .body(Body::empty())
            .map_err(|e| {
                error!("Failed to build redirect response: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            })?)
    } else if handlers::web_client::configured_host(&state)
        .await
        .is_some()
    {
        // A pinned client host serves the application; send the browser there so the whole
        // page load comes from one origin.
        Ok(handlers::web_client::web_root_redirect())
    } else {
        // Servers exist, return the index.html page
        if let Some(content) = Asset::get("index.html") {
            Ok(Response::builder()
                .header("Content-Type", "text/html")
                .body(Body::from(content.data.into_owned()))
                .map_err(|e| {
                    error!("Failed to build index response: {}", e);
                    StatusCode::INTERNAL_SERVER_ERROR
                })?)
        } else {
            // Fallback if index.html is not found in assets
            error!("index.html not found in static assets");
            Err(StatusCode::NOT_FOUND)
        }
    }
}

// Only expose actionable validation messages; database and transport details stay in logs.
fn client_request_error(error: &anyhow::Error) -> &'static str {
    if error
        .downcast_ref::<request_preprocessing::NoAuthorizationSessions>()
        .is_some()
    {
        return "Authentication is required, or the session is no longer valid";
    }
    let message = error.to_string();
    if message.contains("mixed-server playlists are unsupported") {
        "Playlist track or entry is unavailable on the selected server; mixed-server playlists are unsupported"
    } else if message.contains("mixed-server collections are unsupported") {
        "Collection item is unavailable on the selected server; mixed-server collections are unsupported"
    } else if message.contains("Requested user has no mapping on the selected server") {
        "Requested user has no mapping on the selected server"
    } else {
        "Invalid proxy request"
    }
}

/// `ETag` for an asset served from the client embedded in the proxy.
///
/// Derived from the embedded content hash, so it changes exactly when the bytes do.
fn bundled_asset_etag(sha256: &[u8]) -> String {
    format!("\"{}\"", hex::encode(sha256))
}

/// Whether an `If-None-Match` header value already covers `etag`.
///
/// Handles the comma-separated list and the `W/` weak prefix, because a browser that received a
/// 304 once will keep sending whatever form it stored.
fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    if_none_match.split(',').any(|candidate| {
        let candidate = candidate.trim();
        candidate == "*" || candidate.trim_start_matches("W/") == etag
    })
}

/// Builds the response for an asset served from the embedded client.
///
/// Always carries a validator and `Cache-Control: no-cache`. Previously this path sent neither,
/// and that was not merely a missed optimisation: the embedded filenames are not
/// content-addressed - jellyfin-web carries its build hash in the *query string*, so
/// `/web/main.jellyfin.bundle.js` names different bytes in every build. With no validator and no
/// `Cache-Control` at all, a browser is free to apply heuristic freshness and reuse what it has
/// without ever asking again.
///
/// That made pinning [`crate::config::AppConfig::web_client_host`] look like it did nothing. The
/// proxy relays the pinned host's client correctly, but a browser that had already loaded the
/// embedded client on the same origin keeps running it from cache - so every plugin UI the pinned
/// host injects is silently absent, and the only symptom is that the plugins "don't work". It
/// survives a normal reload, and `curl` cannot reproduce it, because curl has no cache.
///
/// `no-cache` means revalidate, not "never store", so the ETag keeps the common case a cheap 304 -
/// and the bytes never leave memory in any event.
fn bundled_asset_response(
    mime: &str,
    etag: &str,
    if_none_match: Option<&str>,
    data: Vec<u8>,
) -> Result<Response<Body>, StatusCode> {
    let builder = Response::builder()
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, "no-cache");

    let built = if if_none_match.is_some_and(|value| etag_matches(value, etag)) {
        builder.status(StatusCode::NOT_MODIFIED).body(Body::empty())
    } else {
        builder
            .header(header::CONTENT_TYPE, mime)
            .body(Body::from(data))
    };

    built.map_err(|e| {
        error!("Failed to build static asset response: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })
}

/// Every route that serves the browser's client application from the pinned origin.
///
/// Built here, parameterised over the handler, so that a test can assemble the same routes with a
/// marker handler and assert what actually matches. Listing them inline in the router instead
/// leaves a test no choice but to restate the patterns, and a restated pattern cannot notice one
/// going missing.
///
/// `/web/` needs an entry of its own. A catch-all does not match an empty remainder and `/web`
/// does not match `/web/`, so the other two patterns leave the trailing-slash form to the
/// fallback - and that is the form clients actually request: it is where [`web_root_redirect`]
/// sends a browser, and what Jellyfin Media Player loads. Falling through served the client
/// embedded in the proxy while `/web/*.bundle.js` was still relayed from the pinned host, so a
/// single page load drew `index.html` from one build and its JavaScript from another. Nothing
/// 404s, because jellyfin-web keeps its build hash in the query string and the filenames are
/// identical across builds; the page simply comes up with none of the plugin scripts the pinned
/// host injects. It survives a hard reload, it affects native clients too, and it cannot be
/// reproduced by requesting `/web/index.html`, which matches the catch-all and is relayed
/// correctly - so every obvious way of checking it says the proxy is fine.
///
/// [`web_root_redirect`]: handlers::web_client::web_root_redirect
fn web_client_routes<S>(handler: MethodRouter<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    Router::new()
        .route("/web", handler.clone())
        .route("/web/", handler.clone())
        .route("/web/{*path}", handler)
}

/// Registers the tab list at every spelling in [`handlers::custom_tabs::CONFIG_PATHS`], driven by
/// that list so the path the plugin asks for cannot drift away from the path that is routed. The
/// plugin's ASP.NET controller matches case-insensitively and axum matches byte for byte, which is
/// how this handler came to be registered at a path nothing ever requested.
fn custom_tabs_routes() -> Router<AppState> {
    let mut router: Router<AppState> = Router::new();
    for path in handlers::custom_tabs::CONFIG_PATHS {
        router = router.route(path, any(handlers::custom_tabs::custom_tabs_config));
    }
    router
}

#[axum::debug_handler]
async fn proxy_handler(
    State(state): State<AppState>,
    req: Request,
) -> Result<Response<Body>, StatusCode> {
    // Session/control routes never fall through, including encoded or mixed-case paths.
    let path_without_prefix = state.remove_prefix_from_path(req.uri().path()).await;
    let decoded = percent_decode_str(path_without_prefix).decode_utf8_lossy();
    let response_profile =
        ResponseProcessingProfile::for_proxy_request(req.method(), path_without_prefix);
    let is_session_path = decoded
        .split('/')
        .find(|part| !part.is_empty())
        .is_some_and(|part| part.eq_ignore_ascii_case("sessions"));
    if is_session_path
        && request_preprocessing::playback_session_action(req.method(), req.uri().path(), &state)
            .await
            .is_none()
    {
        return Err(StatusCode::NOT_IMPLEMENTED);
    }
    // check if a resource was requested
    let path = req.uri().path();
    debug!("Using generic processing for path: {}", path);
    let path = if let Some(path) = path.strip_prefix('/') {
        path
    } else {
        path
    };
    let path = if path.is_empty() { "index.html" } else { path };
    let decoded_path = normalize_asset_lookup_path(&percent_decode_str(path).decode_utf8_lossy());
    if let Some(content) = Asset::get(&decoded_path) {
        let mime = mime_guess::from_path(&decoded_path).first_or_octet_stream();
        let etag = bundled_asset_etag(&content.metadata.sha256_hash());
        let if_none_match = req
            .headers()
            .get(header::IF_NONE_MATCH)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        return bundled_asset_response(
            mime.as_ref(),
            &etag,
            if_none_match.as_deref(),
            content.data.into_owned(),
        );
    }

    // A plugin's assets must come from the origin that served the client that asked for them: a
    // script injected by one server's plugin, answered by another server's copy of it, is how
    // version skew becomes a silently broken page. Decided before any per-request server
    // resolution can send them elsewhere, and after the embedded-asset lookup above so that a
    // mistaken prefix can never shadow the bundled client.
    let plugin_asset_host = handlers::web_client::plugin_asset_host(&state, req.uri().path()).await;
    if let Some(host) = plugin_asset_host {
        return handlers::web_client::relay_to_client_host(&state, &host, req).await;
    }

    let preprocessed = match preprocess_request(req, &state).await {
        Ok(request) => request,
        Err(error) => {
            error!("Failed to preprocess request: {}", error);
            let status = extractors::preprocess_failure_status(&error);
            return Ok((status, client_request_error(&error)).into_response());
        }
    };

    // A plugin route answering about items belongs to every server, not to the one that injected
    // the script, so it is merged before the single-server path below can pin it.
    if let Some(merged) = handlers::plugin_data::merged_plugin_data(&state, &preprocessed).await {
        let body = serde_json::to_vec(&merged?).map_err(|e| {
            error!("Failed to serialize merged plugin data: {}", e);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
        return Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, body.len().to_string())
            .body(Body::from(body))
            .map_err(|e| {
                error!("Failed to build merged plugin data response: {}", e);
                StatusCode::INTERNAL_SERVER_ERROR
            });
    }

    let request_url = preprocessed.request.url().clone();
    let pending_playback_session_update = preprocessed.pending_playback_session_update.clone();
    let original_session_request = preprocessed.original_request.try_clone();
    let response_server = preprocessed.server.clone();
    let response_proxy_api_key = preprocessed
        .auth
        .as_ref()
        .and_then(|auth| auth.token_ref())
        .map(str::to_string);
    trace!(
        "Proxy request details:\n  Original: {:?}\n  Target URL: {}\n  Transformed: {:?}",
        preprocessed.original_request,
        preprocessed.request.url(),
        preprocessed.request
    );

    let request_processing_context = RequestProcessingContext::new(&preprocessed);
    let mut request = preprocessed.request;
    if let Err(error) = state
        .processors
        .process_request_body(&mut request, &request_processing_context, &request_url)
        .await
    {
        return Ok(error.into_response());
    }
    let response = state.reqwest_client.execute(request).await.map_err(|e| {
        error!("Failed to execute proxy request: {}", e);
        StatusCode::BAD_GATEWAY
    })?;

    let status = response.status();
    if status.is_success() {
        if let Some(original) = &original_session_request {
            sessions::observe_playback(&state, original).await;
        }
    }
    if !status.is_success() {
        warn!(
            "Upstream server returned error status: {} for Request to: {}",
            status, request_url
        );
    }
    let mut headers = response.headers().clone();
    let mut body_bytes = response.bytes().await.map_err(|e| {
        error!("Failed to read response body: {}", e);
        StatusCode::BAD_GATEWAY
    })?;

    if status.is_success()
        && response_profile.requires_json()
        && (!is_json_response(&headers) || body_bytes.is_empty())
    {
        return Err(StatusCode::BAD_GATEWAY);
    }
    if is_json_response(&headers) && !body_bytes.is_empty() {
        match serde_json::from_slice::<serde_json::Value>(&body_bytes) {
            Ok(mut json_value) => {
                let was_modified = state
                    .process_response_json(
                        &mut json_value,
                        &response_server,
                        if status.is_success() {
                            response_profile
                        } else {
                            ResponseProcessingProfile::BestEffortMedia
                        },
                        false,
                        response_proxy_api_key.as_deref(),
                    )
                    .await?;

                if was_modified {
                    let processed_body = serde_json::to_vec(&json_value).map_err(|e| {
                        error!("Failed to serialize processed response JSON: {}", e);
                        StatusCode::INTERNAL_SERVER_ERROR
                    })?;

                    debug!("Modified JSON response body for request to {}", request_url);
                    headers.remove(header::CONTENT_LENGTH);
                    headers.remove(header::TRANSFER_ENCODING);
                    headers.insert(
                        header::CONTENT_LENGTH,
                        HeaderValue::from_str(&processed_body.len().to_string()).map_err(|e| {
                            error!("Failed to build response Content-Length header: {}", e);
                            StatusCode::INTERNAL_SERVER_ERROR
                        })?,
                    );
                    body_bytes = processed_body.into();
                }
            }
            Err(e) => {
                if status.is_success() && response_profile.requires_json() {
                    error!("Invalid JSON response for {}: {}", request_url, e);
                    return Err(StatusCode::BAD_GATEWAY);
                }
                warn!(
                    "Skipping JSON response processing for {} because body parsing failed: {}",
                    request_url, e
                );
            }
        }
    }

    let mut response_builder = Response::builder().status(status);

    // Copy headers, filtering out hop-by-hop headers
    for (name, value) in headers.iter() {
        if !is_hop_by_hop_header(name) {
            response_builder = response_builder.header(name, value);
        }
    }

    let response = response_builder.body(Body::from(body_bytes)).map_err(|e| {
        error!("Failed to build response: {}", e);
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    if status.is_success() {
        if let Some(update) = pending_playback_session_update {
            match update.action {
                PlaybackSessionAction::Start => {
                    state.play_sessions.add_session(update.session).await;
                }
                PlaybackSessionAction::Refresh => {
                    let Some(revision) = update.revision else {
                        return Ok(response);
                    };
                    state
                        .play_sessions
                        .refresh_session_for_user(
                            &update.session.session_id,
                            &update.session.user_id,
                            revision,
                        )
                        .await;
                }
                PlaybackSessionAction::Remove => {
                    let Some(revision) = update.revision else {
                        return Ok(response);
                    };
                    state
                        .play_sessions
                        .remove_session_for_user(
                            &update.session.session_id,
                            &update.session.user_id,
                            revision,
                        )
                        .await;
                }
            }
        }
    }

    Ok(response)
}

fn is_json_response(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|content_type| content_type.contains("application/json"))
}

/// Map a request path to the embedded asset key. Clients like the official WebOS
/// app load the UI from `<server>/web/index.html`, but the dist is embedded with
/// root-relative keys, so strip the `/web/` prefix (and map bare `/web` to
/// `index.html`). Unprefixed paths pass through unchanged.
fn normalize_asset_lookup_path(path: &str) -> String {
    if path == "web" || path == "web/" {
        // Bare /web (or /web/) serves the UI entry point just like /.
        return "index.html".to_string();
    }

    match path.strip_prefix("web/") {
        Some(rest) => {
            if rest.is_empty() {
                "index.html".to_string()
            } else {
                rest.to_string()
            }
        }
        None => path.to_string(),
    }
}

async fn shutdown_signal(deletion_task_abort_handle: AbortHandle) {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            error!("Failed to install Ctrl+C handler: {}", e);
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        else {
            error!("Failed to install terminate signal handler");
            std::future::pending::<()>().await;
            return;
        };
        signal.recv().await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => { deletion_task_abort_handle.abort() },
        _ = terminate => { deletion_task_abort_handle.abort() },
    }
}

#[cfg(test)]
mod web_client_route_tests {
    use axum::{body::Body, http::Request, routing::any, Router};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn which_handler(app: Router, path: &str) -> String {
        let response = app
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    /// The real routes from [`super::web_client_routes`], with a marker handler standing in for
    /// the relay, so that what is under test is the registration the router actually performs
    /// rather than a copy of it restated here.
    fn client_routes() -> Router {
        super::web_client_routes(any(|| async { "pinned" })).fallback(|| async { "embedded" })
    }

    /// Every way into the client application has to reach the pinned host. Serving any one of
    /// these from the embedded bundle instead mixes two builds into a single page load: the
    /// filenames are identical across builds because jellyfin-web keeps its build hash in the
    /// query string, so nothing 404s and nothing is logged - the page simply comes up without the
    /// plugin scripts the pinned host injects.
    #[tokio::test]
    async fn every_entry_point_to_the_client_is_pinned() {
        for path in [
            "/web",
            "/web/",
            "/web/index.html",
            "/web/main.jellyfin.bundle.js",
        ] {
            assert_eq!(
                which_handler(client_routes(), path).await,
                "pinned",
                "{path} must be served by the pinned client host"
            );
        }
    }

    /// The matcher behaviour that caused the defect, asserted directly so it cannot quietly come
    /// back if the explicit `/web/` route is ever tidied away as redundant.
    #[tokio::test]
    async fn a_catch_all_does_not_cover_the_trailing_slash_by_itself() {
        let without_explicit_route = Router::new()
            .route("/web", any(|| async { "pinned" }))
            .route("/web/{*path}", any(|| async { "pinned" }))
            .fallback(|| async { "embedded" });

        assert_eq!(
            which_handler(without_explicit_route, "/web/").await,
            "embedded",
            "if this starts returning \"pinned\", axum's matcher has changed and the explicit \
             /web/ route is no longer what keeps the client on one origin"
        );
    }
}

#[cfg(test)]
mod bundled_asset_cache_tests {
    use super::{bundled_asset_etag, bundled_asset_response, etag_matches};
    use axum::http::{header, StatusCode};

    const ETAG: &str = "\"0f1e2d\"";

    /// The regression this exists for. Serving the embedded client with no validator and no
    /// `Cache-Control` lets a browser reuse it on heuristic freshness alone - so after an operator
    /// pins `web_client_host`, the browser keeps running the embedded client it already had and
    /// every plugin UI the pinned host injects stays invisible, through reloads, with nothing
    /// logged and no way to reproduce it with curl.
    #[test]
    fn every_bundled_asset_response_carries_a_validator_and_must_revalidate() {
        let response =
            bundled_asset_response("text/html", ETAG, None, b"<!DOCTYPE html>".to_vec()).unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers().get(header::ETAG).unwrap(), ETAG);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-cache",
            "without this a browser may never revalidate, and a config change never takes effect"
        );
    }

    /// Revalidation has to stay cheap, or `no-cache` would mean re-sending the whole client on
    /// every page load for deployments that pin no host at all.
    #[test]
    fn a_matching_etag_revalidates_as_a_bodyless_304() {
        let response =
            bundled_asset_response("text/html", ETAG, Some(ETAG), b"ignored".to_vec()).unwrap();

        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers().get(header::ETAG).unwrap(), ETAG);
        assert!(
            response.headers().get(header::CONTENT_TYPE).is_none(),
            "a 304 carries no representation"
        );
    }

    /// A stale validator must still produce the asset, or a changed build would never reach the
    /// browser - the same failure in the opposite direction.
    #[test]
    fn a_stale_etag_still_gets_the_asset() {
        let response = bundled_asset_response(
            "text/html",
            ETAG,
            Some("\"a-previous-build\""),
            b"<!DOCTYPE html>".to_vec(),
        )
        .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    /// A browser sends back whatever form it stored, and a reverse proxy in front of this may make
    /// the validator weak, so neither form can be treated as a miss.
    #[test]
    fn etag_matching_handles_weak_validators_and_lists() {
        assert!(etag_matches(ETAG, ETAG));
        assert!(etag_matches("W/\"0f1e2d\"", ETAG), "weak validator");
        assert!(
            etag_matches("\"other\", \"0f1e2d\"", ETAG),
            "comma-separated list"
        );
        assert!(etag_matches("*", ETAG), "wildcard");

        assert!(!etag_matches("\"0f1e2e\"", ETAG), "a different hash");
        assert!(!etag_matches("", ETAG), "no validator at all");
    }

    /// The validator has to follow the bytes, since the filename does not: jellyfin-web keeps its
    /// build hash in the query string, so one path names different content in every build.
    #[test]
    fn the_etag_follows_the_content_hash() {
        let one = bundled_asset_etag(&[0x0f, 0x1e, 0x2d]);
        let other = bundled_asset_etag(&[0x0f, 0x1e, 0x2e]);

        assert_eq!(one, ETAG, "quoted lowercase hex of the content hash");
        assert_ne!(one, other, "different bytes must not share a validator");
    }
}

#[cfg(test)]
mod web_asset_path_tests {
    use super::normalize_asset_lookup_path;

    #[test]
    fn keeps_root_level_paths_unchanged() {
        assert_eq!(normalize_asset_lookup_path("index.html"), "index.html");
        assert_eq!(
            normalize_asset_lookup_path("main.jellyfin.bundle.js"),
            "main.jellyfin.bundle.js"
        );
        assert_eq!(
            normalize_asset_lookup_path("fonts/noto-sans-latin-400-normal.woff2"),
            "fonts/noto-sans-latin-400-normal.woff2"
        );
    }

    #[test]
    fn maps_web_root_to_index_html() {
        assert_eq!(normalize_asset_lookup_path("web"), "index.html");
        assert_eq!(normalize_asset_lookup_path("web/"), "index.html");
    }

    #[test]
    fn strips_web_prefix_for_embedded_assets() {
        assert_eq!(normalize_asset_lookup_path("web/index.html"), "index.html");
        assert_eq!(
            normalize_asset_lookup_path("web/manifest.json"),
            "manifest.json"
        );
        // Query strings never reach this function (path only), but hashed names must
        // survive the strip.
        assert_eq!(
            normalize_asset_lookup_path(
                "web/fonts/noto-sans-latin-400-normal.f5cd7b617bcb047bfaa4.woff2"
            ),
            "fonts/noto-sans-latin-400-normal.f5cd7b617bcb047bfaa4.woff2"
        );
    }

    #[test]
    fn does_not_strip_when_prefix_is_not_exactly_web_slash() {
        // "webfonts" starts with "web" but not with the "web/" directory prefix.
        assert_eq!(
            normalize_asset_lookup_path("webfonts/some-font.ttf"),
            "webfonts/some-font.ttf"
        );
        // Upstream API paths are untouched and keep falling through to proxying.
        assert_eq!(
            normalize_asset_lookup_path("Users/abc/Items"),
            "Users/abc/Items"
        );
    }
}

// Shared with HTTP integration tests so DELETE coverage exercises the production route.
fn item_detail_routes() -> axum::routing::MethodRouter<AppState> {
    get(handlers::items::get_item).delete(proxy_handler)
}

#[cfg(test)]
mod playlist_integration_tests;
