//! Tektii Gateway — unified trading API gateway.
//!
//! Startup sequence:
//!  1. Load config & init telemetry
//!  2. Bind port early (OS queues connections during setup)
//!  3. Create shared infrastructure
//!  4. Register adapters (feature-gated, credential-presence-driven)
//!  5. Connect provider WebSocket streams (from subscriptions)
//!  6. Spawn TTL cleanup tasks
//!  7. Build router and serve with graceful shutdown

use std::env;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use axum::routing::get;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};
use utoipa_swagger_ui::SwaggerUi;

use tektii_gateway_core::adapter::{AdapterRegistry, TradingAdapter};
use tektii_gateway_core::api::middleware::auth_middleware;
use tektii_gateway_core::api::routes::create_gateway_router;
use tektii_gateway_core::api::state::GatewayState;
use tektii_gateway_core::config::{GatewayConfig, load_required_env_vars};
use tektii_gateway_core::events::router::EventRouter;
use tektii_gateway_core::exit_management::ExitHandlerRegistry;
use tektii_gateway_core::metrics::{MetricsHandle, metrics_handler};
use tektii_gateway_core::models::{
    GatewayMode, TradingPlatform, TradingPlatformKind, VALID_PROVIDERS,
};
use tektii_gateway_core::subscription::filter::SubscriptionFilter;
use tektii_gateway_core::telemetry::init_tracing;
use tektii_gateway_core::websocket::connection::WsConnectionManager;
use tektii_gateway_core::websocket::messages::WsMessage;
use tektii_gateway_core::websocket::provider::WebSocketProvider;
use tektii_gateway_core::websocket::registry::ProviderRegistry;
use tektii_gateway_core::websocket::server::ws_handler;

/// Exit status when the strategy acknowledges engine events without their
/// ids (BSD `sysexits` `EX_PROTOCOL`). Used for nothing else.
const EXIT_IDLESS_ACKS: u8 = 76;

/// Collected adapter info for deferred EventRouter registration.
#[derive(Clone)]
struct AdapterInfo {
    platform: TradingPlatform,
    router: Arc<EventRouter>,
    adapter: Arc<dyn TradingAdapter>,
}

#[tokio::main]
#[allow(clippy::too_many_lines)]
async fn main() -> anyhow::Result<ExitCode> {
    let config = GatewayConfig::from_env()?;

    init_tracing("tektii-gateway", env!("CARGO_PKG_VERSION"));

    let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;
    let listener = TcpListener::bind(addr).await?;
    info!("Listening on {}", addr);

    let metrics_handle = Arc::new(MetricsHandle::try_init().ok_or_else(|| {
        anyhow::anyhow!("Failed to initialise metrics — is another recorder already installed?")
    })?);

    let cancel_token = CancellationToken::new();
    let ws_connection_manager = Arc::new(WsConnectionManager::new());
    let subscription_filter = SubscriptionFilter::new(&config.subscriptions);
    let correlation_store =
        std::sync::Arc::new(tektii_gateway_core::correlation::CorrelationStore::new());
    let provider_registry = Arc::new(ProviderRegistry::new(
        ws_connection_manager.clone(),
        subscription_filter,
        cancel_token.clone(),
        config.reconnection.clone(),
        correlation_store.clone(),
    ));
    let exit_handler_registry = Arc::new(ExitHandlerRegistry::new());

    let provider = read_provider()?;
    let mode = read_mode()?;
    let platform = provider.to_platform(mode);
    check_provider_available(provider)?;
    #[cfg(feature = "alpaca")]
    for platform in config.platforms_used() {
        if platform.kind() == TradingPlatformKind::Alpaca {
            tektii_gateway_alpaca::AlpacaWebSocketProvider::check_subscriptions(
                &config.symbols_for_platform(platform),
                &config.events_for_platform(platform),
            )?;
        }
    }
    let credentials = load_required_env_vars(provider)?;

    info!(
        subscription_count = config.subscriptions.len(),
        platforms = ?config.platforms_used(),
        ?provider,
        ?mode,
        "Gateway subscriptions loaded"
    );

    if provider == TradingPlatformKind::Mock {
        info!(
            "Gateway starting in MOCK mode — no broker credentials required. All data is synthetic."
        );
        info!(
            "  REST API:     http://{}:{}/v1/account",
            config.host, config.port
        );
        info!("  WebSocket:    ws://{}:{}/v1/ws", config.host, config.port);
        info!("  Account:      $100,000 USD (simulated)");
        info!("  Symbols:      AAPL (~$150), BTCUSD (~$50k), EURUSD (~$1.08), or any string");
        info!("  Order fills:  ~500ms delay, market price fill");
        info!("  Quotes:       every 2s on subscribed symbols via WebSocket");
    } else {
        match mode {
            GatewayMode::Live => {
                warn!(
                    "Gateway starting in LIVE trading mode. Orders will execute with real funds."
                );
            }
            GatewayMode::Paper => {
                info!(
                    "Gateway starting in PAPER trading mode (default). Set GATEWAY_MODE=live for real trading."
                );
            }
        }
    }

    let (adapter, event_routers_to_register) =
        register_adapter(provider, platform, &credentials, &exit_handler_registry).await?;
    let adapter_registry = AdapterRegistry::new(adapter, platform);
    info!(?platform, "Gateway configured for single provider");

    wire_event_routers_and_trailing_stops(&provider_registry, &event_routers_to_register).await?;

    provider_registry.spawn_position_synthesis_task();

    // Connect provider WebSocket streams in the background (non-blocking) so the
    // gateway can accept strategy connections before the upstream provider
    // (e.g., engine) is available. Critical for backtest mode where startup
    // order is: gateway → strategy → engine.
    //
    // `idless_ack_token` fires when the Tektii strategy acknowledges engine
    // events without their ids; the gateway then ends the run with
    // `EXIT_IDLESS_ACKS`. Other providers never cancel it.
    let idless_ack_token = CancellationToken::new();
    {
        let config = config.clone();
        let idless_ack_token = idless_ack_token.clone();
        let provider_registry = provider_registry.clone();
        let event_routers = event_routers_to_register.clone();
        #[cfg(feature = "mock")]
        let mock_provider = provider == TradingPlatformKind::Mock;
        #[cfg(not(feature = "mock"))]
        let mock_provider = false;
        tokio::spawn(async move {
            #[cfg(feature = "mock")]
            if mock_provider && config.platforms_used().is_empty() {
                let default_symbols = vec![
                    "AAPL".to_string(),
                    "MSFT".to_string(),
                    "BTCUSD".to_string(),
                    "EURUSD".to_string(),
                ];
                // Candles are the most common default for strategies; users who
                // want quote streaming can override via SUBSCRIPTIONS.
                let default_events = vec!["candle".to_string()];
                info!(
                    symbols = ?default_symbols,
                    "Mock mode: auto-subscribing to default symbols (set SUBSCRIPTIONS to override)"
                );
                let result = connect_mock(
                    platform,
                    default_symbols,
                    default_events,
                    &provider_registry,
                    &event_routers,
                )
                .await;
                match result {
                    Ok(()) => info!("Mock provider WebSocket connected with default symbols"),
                    Err(e) => error!("Failed to connect mock provider: {e}"),
                }
                return;
            }

            info!("Provider connection task started");
            connect_providers(
                platform,
                &config,
                &provider_registry,
                &event_routers,
                &idless_ack_token,
            )
            .await;
            info!("Provider connection task completed");
            let _ = mock_provider; // suppress unused warning
        });
    }

    let entry_ttl = Duration::from_secs(config.sl_tp_ttl_hours * 3600);
    let _cleanup_handles = exit_handler_registry.spawn_cleanup_tasks(&cancel_token, entry_ttl);

    tektii_gateway_core::shutdown::read_exit_state_on_startup(&config.exit_state_file).await;

    let gateway_state = GatewayState::new(
        adapter_registry,
        ws_connection_manager.clone(),
        provider_registry.clone(),
        exit_handler_registry.clone(),
        correlation_store,
        config.api_key.clone(),
    );

    if gateway_state.api_key().is_some() {
        info!("API key authentication enabled");
    } else {
        warn!("╔══════════════════════════════════════════════════════════════╗");
        warn!("║  AUTHENTICATION DISABLED — all endpoints are open.         ║");
        warn!("║  Set GATEWAY_API_KEY to require Bearer token / X-API-Key.  ║");
        warn!("╚══════════════════════════════════════════════════════════════╝");
    }

    if config.host == "0.0.0.0" && gateway_state.api_key().is_none() {
        warn!(
            "Gateway is binding to 0.0.0.0 (all interfaces) with no API key — \
             all endpoints are unauthenticated and network-accessible"
        );
    }

    let shutdown_state = gateway_state.clone();

    let (router, api) = create_gateway_router().split_for_parts();
    let metrics_state = metrics_handle;
    let mut app = router
        .route(
            "/v1/ws",
            get(
                |ws: axum::extract::WebSocketUpgrade,
                 state: axum::extract::State<GatewayState>,
                 conn: axum::extract::ConnectInfo<SocketAddr>| async move {
                    ws_handler(ws, state, conn)
                },
            ),
        )
        .with_state(gateway_state.clone());

    if config.enable_swagger {
        info!("Swagger UI enabled at /swagger-ui");
        app = app.merge(SwaggerUi::new("/swagger-ui").url("/api-docs/openapi.json", api));
    } else {
        info!("Swagger UI disabled (set ENABLE_SWAGGER=true to enable)");
    }

    // Auth middleware applied AFTER all routes are assembled so that merged
    // routes (e.g. Swagger UI) are also covered. Public paths (/health,
    // /metrics, /livez, /readyz) are exempted inside the middleware itself.
    let app = app
        .route_service("/metrics", get(metrics_handler).with_state(metrics_state))
        .layer(axum::middleware::from_fn_with_state(
            gateway_state,
            auth_middleware,
        ));

    info!("Gateway ready — serving on {}", addr);

    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal());

    tokio::select! {
        result = server => result?,
        () = idless_ack_token.cancelled() => {
            info!(
                exit_status = EXIT_IDLESS_ACKS,
                "Gateway stopped: strategy acknowledges engine events without event ids"
            );
            // The graceful sequence is skipped on purpose: the process must
            // end before the strategy or the engine learns the run is over,
            // so an orchestrator that records the first container to exit
            // sees this status. Both sockets close because the process ends.
            // Nothing here runs destructors: anything that needs a flush at
            // exit (a buffered log writer, a pushed metric) must be handled
            // on this path before the call.
            std::process::exit(i32::from(EXIT_IDLESS_ACKS));
        }
    }

    // Axum graceful shutdown already drained in-flight requests above.
    tektii_gateway_core::shutdown::run_shutdown_sequence(
        &ws_connection_manager,
        &shutdown_state,
        &exit_handler_registry,
        &config.exit_state_file,
        &provider_registry,
        &cancel_token,
    )
    .await;

    Ok(ExitCode::SUCCESS)
}

/// Wire EventRouters into the ProviderRegistry and set up trailing stop handlers.
async fn wire_event_routers_and_trailing_stops(
    provider_registry: &Arc<ProviderRegistry>,
    event_routers: &[AdapterInfo],
) -> anyhow::Result<()> {
    let ws_price_source = Arc::new(tektii_gateway_core::trailing_stop::WebSocketPriceSource::new());
    provider_registry
        .set_price_source(ws_price_source.clone())
        .await;

    for info in event_routers {
        provider_registry
            .register_event_router(info.platform, info.router.clone(), info.adapter.clone())
            .await?;

        let stop_executor = Arc::new(
            tektii_gateway_core::trailing_stop::AdapterStopOrderExecutor::new(
                info.adapter.clone(),
                info.platform,
            ),
        );
        let trailing_handler =
            tektii_gateway_core::trailing_stop::TrailingStopHandler::new_arc_with_quote_subscriber(
                ws_price_source.clone(),
                stop_executor,
                info.platform,
                tektii_gateway_core::trailing_stop::TrailingStopConfig::default(),
                provider_registry.clone(),
            );
        if info
            .router
            .set_trailing_stop_handler(trailing_handler.clone())
            .is_err()
        {
            warn!(platform = ?info.platform, "Trailing stop handler already set on EventRouter");
        }
    }

    Ok(())
}

/// Resolve on SIGINT or SIGTERM.
async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();

    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("failed to install SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => info!("Received SIGINT"),
            _ = terminate.recv() => info!("Received SIGTERM"),
        }
    }

    #[cfg(not(unix))]
    {
        ctrl_c.await.expect("failed to listen for ctrl-c");
        info!("Received SIGINT");
    }
}

/// Read `GATEWAY_PROVIDER` from the environment.
fn read_provider() -> anyhow::Result<TradingPlatformKind> {
    let raw = env::var("GATEWAY_PROVIDER").map_err(|_| {
        anyhow::anyhow!("GATEWAY_PROVIDER is required. Set it to one of: {VALID_PROVIDERS}")
    })?;
    raw.parse::<TradingPlatformKind>().map_err(|_| {
        anyhow::anyhow!("invalid GATEWAY_PROVIDER='{raw}': valid values are {VALID_PROVIDERS}")
    })
}

/// Read `GATEWAY_MODE` from the environment (default: `paper`).
fn read_mode() -> anyhow::Result<GatewayMode> {
    match env::var("GATEWAY_MODE") {
        Ok(raw) => raw
            .parse::<GatewayMode>()
            .map_err(|e| anyhow::anyhow!("{e}")),
        Err(_) => Ok(GatewayMode::default()),
    }
}

/// Verify the selected provider is not switched off and its cargo feature is
/// enabled in this build.
fn check_provider_available(provider: TradingPlatformKind) -> anyhow::Result<()> {
    let (enabled, feature) = match provider {
        TradingPlatformKind::Alpaca => (cfg!(feature = "alpaca"), "alpaca"),
        // Binance retired the endpoint the adapter gets order events from
        // (`POST /api/v3/userDataStream`), so fills and exits would be missed.
        TradingPlatformKind::BinanceSpot => anyhow::bail!(
            "GATEWAY_PROVIDER='{provider}' is disabled — the gateway receives no order fills \
             from Binance Spot, so it would never place a stop-loss or take-profit. \
             Available providers: {VALID_PROVIDERS}"
        ),
        // UK-restricted: Binance derivatives/margin unavailable to UK retail (FCA)
        TradingPlatformKind::BinanceFutures
        | TradingPlatformKind::BinanceMargin
        | TradingPlatformKind::BinanceCoinFutures => anyhow::bail!(
            "GATEWAY_PROVIDER='{provider}' is disabled — Binance derivatives and margin \
             trading are restricted for UK retail customers by the FCA. \
             Available providers: {VALID_PROVIDERS}"
        ),
        TradingPlatformKind::Oanda => (cfg!(feature = "oanda"), "oanda"),
        TradingPlatformKind::Saxo => (cfg!(feature = "saxo"), "saxo"),
        TradingPlatformKind::Tektii => (cfg!(feature = "tektii"), "tektii"),
        TradingPlatformKind::Mock => (cfg!(feature = "mock"), "mock"),
    };
    if !enabled {
        anyhow::bail!(
            "GATEWAY_PROVIDER='{provider}' requires the '{feature}' cargo feature, \
             which is not enabled in this build"
        );
    }
    Ok(())
}

/// Register the single adapter based on explicit provider selection.
// `unused_async`: the only `.await` in this function is `SaxoAdapter::new`, which
// sits behind `#[cfg(feature = "saxo")]`. Every other provider constructs its
// adapter synchronously, so any feature set without `saxo` leaves zero await
// points here. The function must stay `async` regardless — the saxo arm needs it,
// and the caller awaits it unconditionally.
#[allow(unused_variables, clippy::too_many_lines, clippy::unused_async)]
async fn register_adapter(
    provider: TradingPlatformKind,
    platform: TradingPlatform,
    credentials: &[String],
    exit_handler_registry: &Arc<ExitHandlerRegistry>,
) -> anyhow::Result<(Arc<dyn TradingAdapter>, Vec<AdapterInfo>)> {
    match provider {
        #[cfg(feature = "alpaca")]
        TradingPlatformKind::Alpaca => {
            use tektii_gateway_alpaca::{AlpacaAdapter, AlpacaCredentials};

            let mut creds = AlpacaCredentials::new(&credentials[0], &credentials[1]);
            if let Ok(url) = env::var("ALPACA_BASE_URL") {
                creds = creds.with_base_url(url);
            }
            if let Ok(url) = env::var("ALPACA_DATA_URL") {
                creds = creds.with_data_url(url);
            }
            if let Ok(feed) = env::var("ALPACA_FEED") {
                creds = creds.with_feed(feed);
            }

            let (tx, _) = broadcast::channel::<WsMessage>(256);
            let adapter = Arc::new(AlpacaAdapter::new(&creds, tx, platform)?);

            exit_handler_registry.register(platform, adapter.exit_handler());
            let info = AdapterInfo {
                platform,
                router: adapter.event_router(),
                adapter: adapter.clone(),
            };
            info!(?platform, "Alpaca adapter registered");
            Ok((adapter, vec![info]))
        }

        #[cfg(feature = "oanda")]
        TradingPlatformKind::Oanda => {
            use tektii_gateway_oanda::OandaAdapter;

            let creds = oanda_credentials(&credentials[0], &credentials[1], |k| env::var(k).ok());

            let (tx, _) = broadcast::channel::<WsMessage>(256);
            let adapter = Arc::new(OandaAdapter::new(&creds, tx, platform)?);

            exit_handler_registry.register(platform, adapter.exit_handler());
            let info = AdapterInfo {
                platform,
                router: adapter.event_router(),
                adapter: adapter.clone(),
            };
            info!(?platform, "Oanda adapter registered");
            Ok((adapter, vec![info]))
        }

        #[cfg(feature = "saxo")]
        TradingPlatformKind::Saxo => {
            use secrecy::SecretBox;
            use tektii_gateway_saxo::{SaxoAdapter, SaxoCredentials};

            let creds = SaxoCredentials {
                client_id: credentials[0].clone(),
                client_secret: SecretBox::new(Box::new(credentials[1].clone())),
                account_key: credentials[2].clone(),
                access_token: env::var("SAXO_ACCESS_TOKEN")
                    .ok()
                    .map(|t| SecretBox::new(Box::new(t))),
                refresh_token: env::var("SAXO_REFRESH_TOKEN")
                    .ok()
                    .map(|t| SecretBox::new(Box::new(t))),
                rest_url: env::var("SAXO_BASE_URL").ok(),
                auth_url: None,
                ws_url: env::var("SAXO_STREAM_URL").ok(),
                precheck_orders: None,
            };

            let (tx, _) = broadcast::channel::<WsMessage>(256);
            let adapter = Arc::new(SaxoAdapter::new(&creds, tx, platform).await?);

            // Stored so that connect_saxo can create a stream that shares its token.
            let _ = SAXO_ADAPTER.set(Arc::clone(&adapter));

            exit_handler_registry.register(platform, adapter.exit_handler());
            let info = AdapterInfo {
                platform,
                router: adapter.event_router(),
                adapter: adapter.clone(),
            };
            info!(?platform, "Saxo adapter registered");
            Ok((adapter, vec![info]))
        }

        #[cfg(feature = "tektii")]
        TradingPlatformKind::Tektii => {
            use tektii_gateway_tektii::{TektiiAdapter, TektiiCredentials};

            let mut creds = TektiiCredentials::new(&credentials[0], &credentials[1]);
            if let Ok(api_key) = env::var("TEKTII_API_KEY") {
                creds = creds.with_api_key(api_key);
            }

            let (tx, _) = broadcast::channel::<WsMessage>(256);
            let adapter = Arc::new(TektiiAdapter::new(&creds, tx)?);

            exit_handler_registry.register(platform, adapter.exit_handler());
            let info = AdapterInfo {
                platform,
                router: adapter.event_router(),
                adapter: adapter.clone(),
            };
            info!(?platform, "Tektii adapter registered");
            Ok((adapter, vec![info]))
        }

        #[cfg(feature = "mock")]
        TradingPlatformKind::Mock => {
            use tektii_gateway_mock::MockProviderAdapter;

            let (tx, _) = broadcast::channel::<WsMessage>(256);
            let mut mock_adapter = MockProviderAdapter::new(tx, platform);
            if let Ok(raw) = env::var("MOCK_PARTIAL_FILL_RATIO") {
                match raw.parse::<rust_decimal::Decimal>() {
                    Ok(ratio) => mock_adapter = mock_adapter.with_partial_fill_ratio(ratio),
                    Err(e) => warn!("Invalid MOCK_PARTIAL_FILL_RATIO '{raw}': {e} — ignoring"),
                }
            }
            let adapter = Arc::new(mock_adapter);

            // Store the adapter so connect_mock can create a WS provider that shares
            // the same PriceGenerator and event sink
            let _ = MOCK_ADAPTER.set(Arc::clone(&adapter));

            exit_handler_registry.register(platform, adapter.exit_handler());
            let info = AdapterInfo {
                platform,
                router: adapter.event_router(),
                adapter: adapter.clone(),
            };
            info!(?platform, "Mock adapter registered");
            Ok((adapter, vec![info]))
        }

        // Feature not enabled — unreachable after check_provider_available
        #[allow(unreachable_patterns)]
        _ => anyhow::bail!("Provider '{provider}' is not available in this build"),
    }
}

/// Connect a provider and register it with the registry.
async fn connect_and_register_provider(
    provider: Box<dyn WebSocketProvider>,
    provider_config: tektii_gateway_core::websocket::provider::ProviderConfig,
    provider_registry: &Arc<ProviderRegistry>,
    platform: TradingPlatform,
    symbols: Vec<String>,
    event_types: Vec<String>,
) -> Result<(), String> {
    match provider.connect(provider_config).await {
        Ok(stream) => provider_registry
            .register_provider(platform, provider, stream, symbols, event_types)
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(feature = "alpaca")]
async fn connect_alpaca(
    platform: TradingPlatform,
    symbols: Vec<String>,
    event_types: Vec<String>,
    provider_registry: &Arc<ProviderRegistry>,
) -> Result<(), String> {
    use tektii_gateway_alpaca::AlpacaWebSocketProvider;
    use tektii_gateway_core::websocket::provider::{Credentials, ProviderConfig};

    let feed = env::var("ALPACA_FEED").unwrap_or_else(|_| "iex".to_string());

    // Share the adapter's bracket-link map with the provider: Alpaca reports a
    // bracket on the entry only, and for a bracket placed outside the gateway
    // the trading stream is where that entry is first seen. Without the shared
    // handle the sighting is lost and the legs report no parent.
    let mut provider = AlpacaWebSocketProvider::new(feed);
    let adapter = provider_registry.get_trading_adapter(platform).await;
    if adapter.is_none() {
        // Named in a subscription, but not the platform this gateway trades on.
        provider = provider.with_orders_only_if_subscribed();
    } else if let Some(links) = adapter.and_then(|adapter| adapter.native_bracket_links()) {
        provider = provider.with_bracket_links(links);
    } else {
        // Registration precedes this call, so reaching here means the wiring
        // broke: the provider would record into a map nobody reads, and the
        // symptom — legs missing a parent — appears far from the cause.
        warn!(
            ?platform,
            "Alpaca adapter shared no bracket links; brackets seen only on the \
             trading stream will report no parent order on their legs"
        );
    }
    let provider = Box::new(provider);
    let provider_config = ProviderConfig {
        platform,
        symbols: symbols.clone(),
        event_types: event_types.clone(),
        credentials: Some(Credentials::new(
            env::var("ALPACA_API_KEY").unwrap_or_default(),
            env::var("ALPACA_API_SECRET").unwrap_or_default(),
        )),
        tektii_params: None,
    };

    connect_and_register_provider(
        provider,
        provider_config,
        provider_registry,
        platform,
        symbols,
        event_types,
    )
    .await
}

#[cfg(feature = "binance")]
async fn connect_binance(
    platform: TradingPlatform,
    symbols: Vec<String>,
    event_types: Vec<String>,
    provider_registry: &Arc<ProviderRegistry>,
) -> Result<(), String> {
    use tektii_gateway_binance::BinanceWebSocketProvider;
    use tektii_gateway_core::arc_secret_from_string;
    use tektii_gateway_core::websocket::provider::{Credentials, ProviderConfig};

    let api_key = arc_secret_from_string(env::var("BINANCE_API_KEY").unwrap_or_default());
    let provider = Box::new(BinanceWebSocketProvider::new(platform, api_key));
    let provider_config = ProviderConfig {
        platform,
        symbols: symbols.clone(),
        event_types: event_types.clone(),
        credentials: Some(Credentials::new(
            env::var("BINANCE_API_KEY").unwrap_or_default(),
            env::var("BINANCE_API_SECRET").unwrap_or_default(),
        )),
        tektii_params: None,
    };

    connect_and_register_provider(
        provider,
        provider_config,
        provider_registry,
        platform,
        symbols,
        event_types,
    )
    .await
}

/// Build OANDA credentials with the optional `OANDA_BASE_URL` / `OANDA_STREAM_URL`
/// overrides. Shared by the adapter and the streaming provider so both honour
/// the same variables.
#[cfg(feature = "oanda")]
fn oanda_credentials(
    api_key: &str,
    account_id: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> tektii_gateway_oanda::OandaCredentials {
    let mut creds = tektii_gateway_oanda::OandaCredentials::new(api_key, account_id);
    if let Some(url) = lookup("OANDA_BASE_URL") {
        creds = creds.with_rest_url(url);
    }
    if let Some(url) = lookup("OANDA_STREAM_URL") {
        creds = creds.with_stream_url(url);
    }
    creds
}

#[cfg(feature = "oanda")]
async fn connect_oanda(
    platform: TradingPlatform,
    symbols: Vec<String>,
    event_types: Vec<String>,
    provider_registry: &Arc<ProviderRegistry>,
) -> Result<(), String> {
    use tektii_gateway_core::websocket::provider::{Credentials, ProviderConfig};
    use tektii_gateway_oanda::OandaWebSocketProvider;

    let api_key = env::var("OANDA_API_KEY").unwrap_or_default();
    let account_id = env::var("OANDA_ACCOUNT_ID").unwrap_or_default();
    let creds = oanda_credentials(&api_key, &account_id, |k| env::var(k).ok());

    // Share the adapter's outbound event sender with the provider so the
    // adapter's REST order path can publish fills onto the same stream
    // strategies receive from (deduped against the transaction stream's
    // copy by transaction id).
    let mut provider = OandaWebSocketProvider::new(&creds, platform);
    if let Some(event_tx) = provider_registry
        .get_trading_adapter(platform)
        .await
        .and_then(|adapter| adapter.provider_event_sender())
    {
        provider = provider.with_event_tx(event_tx);
    } else {
        // Same silent-failure hazard as the Alpaca path above: fills from the
        // REST order response would reach strategies only if the transaction
        // stream happens to deliver its copy.
        warn!(
            ?platform,
            "Oanda adapter shared no event sender; REST order fills will reach \
             strategies only via the transaction stream"
        );
    }
    let provider = Box::new(provider);
    let provider_config = ProviderConfig {
        platform,
        symbols: symbols.clone(),
        event_types: event_types.clone(),
        credentials: Some(Credentials::new(api_key, account_id)),
        tektii_params: None,
    };

    connect_and_register_provider(
        provider,
        provider_config,
        provider_registry,
        platform,
        symbols,
        event_types,
    )
    .await
}

#[cfg(feature = "saxo")]
/// Shared Saxo adapter — set during registration, used by the stream to renew the
/// same access token and to cancel a limit close once its position has gone.
static SAXO_ADAPTER: std::sync::OnceLock<Arc<tektii_gateway_saxo::SaxoAdapter>> =
    std::sync::OnceLock::new();

#[cfg(feature = "saxo")]
async fn connect_saxo(
    platform: TradingPlatform,
    symbols: Vec<String>,
    event_types: Vec<String>,
    provider_registry: &Arc<ProviderRegistry>,
) -> Result<(), String> {
    use secrecy::SecretBox;
    use tektii_gateway_core::websocket::provider::ProviderConfig;
    use tektii_gateway_saxo::{SaxoCredentials, SaxoWebSocketProvider};

    let creds = SaxoCredentials {
        client_id: env::var("SAXO_APP_KEY").unwrap_or_default(),
        client_secret: SecretBox::new(Box::new(env::var("SAXO_APP_SECRET").unwrap_or_default())),
        account_key: env::var("SAXO_ACCOUNT_KEY").unwrap_or_default(),
        access_token: env::var("SAXO_ACCESS_TOKEN")
            .ok()
            .map(|t| SecretBox::new(Box::new(t))),
        refresh_token: env::var("SAXO_REFRESH_TOKEN")
            .ok()
            .map(|t| SecretBox::new(Box::new(t))),
        rest_url: env::var("SAXO_BASE_URL").ok(),
        auth_url: None,
        ws_url: env::var("SAXO_STREAM_URL").ok(),
        precheck_orders: None,
    };

    match SaxoWebSocketProvider::new(&creds, platform) {
        Ok(provider) => {
            let adapter = SAXO_ADAPTER.get().ok_or("Saxo adapter not initialised")?;
            let provider = Box::new(provider.with_adapter(Arc::clone(adapter)));
            let provider_config = ProviderConfig {
                platform,
                symbols: symbols.clone(),
                event_types: event_types.clone(),
                credentials: None,
                tektii_params: None,
            };

            connect_and_register_provider(
                provider,
                provider_config,
                provider_registry,
                platform,
                symbols,
                event_types,
            )
            .await
        }
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(feature = "tektii")]
async fn connect_tektii(
    platform: TradingPlatform,
    symbols: Vec<String>,
    event_types: Vec<String>,
    provider_registry: &Arc<ProviderRegistry>,
    event_routers: &[AdapterInfo],
    idless_ack_token: &CancellationToken,
) -> Result<(), String> {
    use tektii_gateway_core::websocket::provider::ProviderConfig;
    use tektii_gateway_tektii::TektiiWebSocketProvider;

    let ws_url = env::var("TEKTII_ENGINE_WS_URL").unwrap_or_default();

    let Some(event_router) = event_routers
        .iter()
        .find(|info| info.platform == platform)
        .map(|info| info.router.clone())
    else {
        return Err(format!("No event router registered for {platform:?}"));
    };

    // No SubscriptionFilter is built here: the engine validates `SUBSCRIPTIONS`
    // at startup against its instrument catalog and only emits events for the
    // resolved set. The provider declares `filters_events_upstream() = true`
    // so the registry rebroadcasts every event the engine sends, apart from
    // order events the strategy did not subscribe to.
    let provider = Box::new(TektiiWebSocketProvider::new(
        ws_url,
        event_router,
        platform,
        idless_ack_token.clone(),
    ));

    let provider_config = ProviderConfig {
        platform,
        symbols: symbols.clone(),
        event_types: event_types.clone(),
        credentials: None,
        tektii_params: None,
    };

    // The engine starts replaying its simulation the moment the gateway opens
    // this WebSocket, so it must be the last thing to happen — every other part
    // of the gateway is already up by now. The gateway serves a single strategy;
    // wait for it to attach before connecting, otherwise the engine emits its
    // first events into the void and the ACK stream desynchronises (engine halts
    // on consecutive ACK mismatch).
    info!("Waiting for the strategy to connect before starting the engine");
    provider_registry.wait_for_strategy().await;
    info!("Strategy connected — connecting to engine to begin the backtest");

    let stream = provider
        .connect(provider_config)
        .await
        .map_err(|e| e.to_string())?;

    // Register the ACK bridge with the provider registry so strategy ACKs
    // are forwarded to the engine (critical for simulation time sync)
    if let Some(bridge) = provider.ack_bridge().await {
        provider_registry.set_tektii_ack_bridge(bridge).await;
    }

    provider_registry
        .register_provider(platform, provider, stream, symbols, event_types)
        .await
        .map_err(|e| e.to_string())
}

#[cfg(feature = "mock")]
/// Shared mock adapter — set during registration, used to create the WS provider
/// with the same PriceGenerator and event sink.
static MOCK_ADAPTER: std::sync::OnceLock<Arc<tektii_gateway_mock::MockProviderAdapter>> =
    std::sync::OnceLock::new();

#[cfg(feature = "mock")]
async fn connect_mock(
    platform: TradingPlatform,
    symbols: Vec<String>,
    event_types: Vec<String>,
    provider_registry: &Arc<ProviderRegistry>,
    event_routers: &[AdapterInfo],
) -> Result<(), String> {
    use tektii_gateway_core::websocket::provider::ProviderConfig;

    let _ = event_routers;

    let adapter = MOCK_ADAPTER.get().ok_or("Mock adapter not initialised")?;

    let provider = Box::new(adapter.create_ws_provider());
    let provider_config = ProviderConfig {
        platform,
        symbols: symbols.clone(),
        event_types: event_types.clone(),
        credentials: None,
        tektii_params: None,
    };

    connect_and_register_provider(
        provider,
        provider_config,
        provider_registry,
        platform,
        symbols,
        event_types,
    )
    .await
}

/// Connect the WebSocket provider of the `configured` platform, and of any other named
/// in a subscription.
///
/// The configured one does not depend on the subscriptions: the gateway places exits
/// when that stream tells it of a fill.
#[allow(unused_variables)]
async fn connect_providers(
    configured: TradingPlatform,
    config: &GatewayConfig,
    provider_registry: &Arc<ProviderRegistry>,
    event_routers: &[AdapterInfo],
    idless_ack_token: &CancellationToken,
) {
    let mut platforms = config.platforms_used();
    platforms.insert(configured);
    info!(
        count = platforms.len(),
        ?platforms,
        "Connecting providers for platforms"
    );
    for platform in platforms {
        let symbols = config.symbols_for_platform(platform);
        let event_types = config.events_for_platform(platform);

        info!(
            ?platform,
            ?symbols,
            ?event_types,
            "Connecting provider WebSocket"
        );

        let result: Result<(), String> = match platform.kind() {
            #[cfg(feature = "alpaca")]
            tektii_gateway_core::models::TradingPlatformKind::Alpaca => {
                connect_alpaca(platform, symbols, event_types, provider_registry).await
            }

            #[cfg(feature = "binance")]
            tektii_gateway_core::models::TradingPlatformKind::BinanceSpot
            | tektii_gateway_core::models::TradingPlatformKind::BinanceFutures
            | tektii_gateway_core::models::TradingPlatformKind::BinanceMargin
            | tektii_gateway_core::models::TradingPlatformKind::BinanceCoinFutures => {
                connect_binance(platform, symbols, event_types, provider_registry).await
            }

            #[cfg(feature = "oanda")]
            tektii_gateway_core::models::TradingPlatformKind::Oanda => {
                connect_oanda(platform, symbols, event_types, provider_registry).await
            }

            #[cfg(feature = "saxo")]
            tektii_gateway_core::models::TradingPlatformKind::Saxo => {
                connect_saxo(platform, symbols, event_types, provider_registry).await
            }

            #[cfg(feature = "tektii")]
            tektii_gateway_core::models::TradingPlatformKind::Tektii => {
                connect_tektii(
                    platform,
                    symbols,
                    event_types,
                    provider_registry,
                    event_routers,
                    idless_ack_token,
                )
                .await
            }

            #[cfg(feature = "mock")]
            tektii_gateway_core::models::TradingPlatformKind::Mock => {
                connect_mock(
                    platform,
                    symbols,
                    event_types,
                    provider_registry,
                    event_routers,
                )
                .await
            }

            // Catch-all for feature-disabled platforms
            #[allow(unreachable_patterns)]
            _ => {
                warn!(
                    ?platform,
                    "Provider feature not enabled, skipping WebSocket connection"
                );
                Ok(())
            }
        };

        match result {
            Ok(()) => info!(?platform, "Provider WebSocket connected"),
            Err(e) => error!(?platform, error = %e, "Failed to connect provider WebSocket"),
        }
    }
}

#[cfg(all(test, feature = "oanda"))]
mod oanda_credentials_tests {
    use super::oanda_credentials;

    #[test]
    fn applies_base_and_stream_url_overrides() {
        let creds = oanda_credentials("key", "acct", |k| match k {
            "OANDA_BASE_URL" => Some("http://mock-rest".to_string()),
            "OANDA_STREAM_URL" => Some("http://mock-stream".to_string()),
            _ => None,
        });
        assert_eq!(creds.rest_url.as_deref(), Some("http://mock-rest"));
        assert_eq!(creds.stream_url.as_deref(), Some("http://mock-stream"));
    }

    #[test]
    fn ignores_legacy_rest_url_name() {
        let creds = oanda_credentials("key", "acct", |k| {
            (k == "OANDA_REST_URL").then(|| "http://wrong".to_string())
        });
        assert!(creds.rest_url.is_none());
    }
}
