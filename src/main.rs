mod tls;
use anyhow::{Context, ensure};
use cloud_plugin_billing::{
    Endpoint, Service,
    model::{slug, valid_id},
    router,
};
use deadpool_postgres::{Manager, Pool};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_postgres::{NoTls, config::Host};
use zeroize::Zeroizing;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: SocketAddr,
    installation: String,
    operator_token_file: PathBuf,
    customer_token_file: Option<PathBuf>,
    gateway_token_file: PathBuf,
    tls: Option<tls::Config>,
    #[serde(default)]
    providers: BTreeMap<String, Provider>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Provider {
    origin: String,
    token_file: PathBuf,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_ansi(false).init();
    let file = std::env::args_os()
        .nth(1)
        .context("usage: cloud-plugin-billing CONFIG.yml")?;
    let config: Config = yaml_serde::from_slice(&std::fs::read(file)?)
        .map_err(|_| anyhow::anyhow!("invalid billing configuration"))?;
    ensure!(
        config.listen.ip().is_loopback() && valid_id(&config.installation),
        "invalid billing listener or installation"
    );
    let token = read_secret(&config.operator_token_file, b"")?;
    let gateway = read_secret(&config.gateway_token_file, b"")?;
    let customer = config
        .customer_token_file
        .as_deref()
        .map(|p| read_secret(p, b""))
        .transpose()?;
    let mut providers = BTreeMap::new();
    for (alias, p) in config.providers {
        let address = p
            .origin
            .strip_prefix("http://")
            .context("provider must use a private loopback endpoint")?
            .parse::<SocketAddr>()?;
        ensure!(
            slug(&alias) && address.ip().is_loopback() && address.port() > 0,
            "invalid provider binding"
        );
        let key = read_secret(&p.token_file, b"")?;
        ensure!(
            key.len() >= 32 && key != token && key != gateway && customer.as_ref() != Some(&key),
            "use separate provider credentials"
        );
        providers.insert(
            alias,
            Endpoint {
                origin: format!("http://{address}"),
                token: Zeroizing::new(std::str::from_utf8(&key)?.into()),
            },
        );
    }
    let dsn = Zeroizing::new(std::env::var("BILLING_DSN").context("missing BILLING_DSN")?);
    let pg: tokio_postgres::Config = dsn
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid billing database settings"))?;
    ensure!(
        !pg.get_hosts().is_empty()
            && pg.get_hostaddrs().iter().all(std::net::IpAddr::is_loopback)
            && pg.get_hosts().iter().all(|h| match h {
                Host::Unix(_) => true,
                Host::Tcp(host) => host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|v| v.is_loopback()),
            }),
        "local billing database required"
    );
    drop(dsn);
    let pool = Pool::builder(Manager::new(pg, NoTls))
        .max_size(16)
        .build()?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(60))
        .build()?;
    let service = Arc::new(Service {
        installation: config.installation,
        customer,
        pool,
        token,
        gateway,
        providers,
        client,
    });
    let router = router(service.clone()).await?;
    let listener = tokio::net::TcpListener::bind(config.listen).await?;
    let secure = match config.tls {
        Some(config) => Some(tls::Listener::bind(config).await?),
        None => None,
    };
    let _worker = tokio::spawn(cloud_plugin_billing::worker::run(service));
    tracing::info!(address = %listener.local_addr()?, "Billing listening");
    if let Some(secure) = secure {
        use axum::serve::Listener;
        tracing::info!(tls_address = %secure.local_addr()?, "Billing TLS listening");
        tokio::try_join!(
            axum::serve(listener, router.clone())
                .with_graceful_shutdown(shutdown())
                .into_future(),
            axum::serve(secure, router)
                .with_graceful_shutdown(shutdown())
                .into_future(),
        )?;
    } else {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown())
            .await?;
    }
    Ok(())
}
fn read_private_file(path: &Path, limit: usize) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .context("cannot open provider secret file")?;
    let mut file = std::fs::File::from(fd);
    ensure!(file.metadata()?.is_file(), "secret must be a regular file");
    let mut secret = Zeroizing::new(vec![0; limit + 1]);
    let mut length = 0;
    while length < secret.len() {
        let read = file.read(&mut secret[length..])?;
        if read == 0 {
            break;
        }
        length += read;
    }
    secret.truncate(length);
    ensure!(secret.len() <= limit, "invalid provider secret");
    Ok(secret)
}

fn read_secret(path: &Path, prefix: &[u8]) -> anyhow::Result<Zeroizing<Vec<u8>>> {
    let mut secret = read_private_file(path, 512)?;
    let size = secret
        .iter()
        .rposition(|byte| !matches!(byte, b'\r' | b'\n'))
        .map_or(0, |index| index + 1);
    secret.truncate(size);
    ensure!(
        secret.strip_prefix(prefix).is_some_and(|suffix| {
            !suffix.is_empty()
                && suffix
                    .iter()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        }),
        "invalid provider secret"
    );
    Ok(secret)
}

async fn shutdown() {
    let terminate = async {
        if let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            signal.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {},
        _ = terminate => {},
    }
}
