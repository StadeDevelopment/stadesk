use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use quinn::Endpoint;
use stadesk_core::{Identity, PublicIdentity, StaDeskId};
use stadesk_net::{
    DirectAcceptor, HostRegistration, IncomingRequest, NetError, RelayRole, SecureChannel,
    ServerAddress, connect_direct, join_relay, punch, request_connection,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::error::SessionError;
use crate::host::{HostSettings, serve};

const DIRECT_ATTEMPT: Duration = Duration::from_secs(3);
const DIRECT_HEAD_START: Duration = Duration::from_millis(1_200);
const DIRECT_WAIT: Duration = Duration::from_secs(10);
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Automatic,
    RelayOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    Direct,
    Relay,
}

#[derive(Debug, Clone)]
pub struct LinkMonitor(quinn::Connection);

impl LinkMonitor {
    pub fn received_datagrams(&self) -> u64 {
        self.0.stats().udp_rx.datagrams
    }
}

pub async fn connect(
    endpoint: &Endpoint,
    server: &ServerAddress,
    identity: &Identity,
    target: StaDeskId,
    route: Route,
) -> Result<(SecureChannel, Path), SessionError> {
    connect_with_pin(endpoint, server, identity, target, route, None)
        .await
        .map(|(channel, path, _)| (channel, path))
}

pub async fn connect_pinned(
    endpoint: &Endpoint,
    server: &ServerAddress,
    identity: &Identity,
    pin: &PublicIdentity,
    route: Route,
) -> Result<(SecureChannel, Path), SessionError> {
    connect_monitored(endpoint, server, identity, pin, route)
        .await
        .map(|(channel, path, _)| (channel, path))
}

pub async fn connect_monitored(
    endpoint: &Endpoint,
    server: &ServerAddress,
    identity: &Identity,
    pin: &PublicIdentity,
    route: Route,
) -> Result<(SecureChannel, Path, LinkMonitor), SessionError> {
    connect_with_pin(endpoint, server, identity, pin.id(), route, Some(pin)).await
}

async fn connect_with_pin(
    endpoint: &Endpoint,
    server: &ServerAddress,
    identity: &Identity,
    target: StaDeskId,
    route: Route,
    pin: Option<&PublicIdentity>,
) -> Result<(SecureChannel, Path, LinkMonitor), SessionError> {
    let secure = |send, recv| async move {
        match pin {
            Some(public) => SecureChannel::initiate_pinned(send, recv, identity, public).await,
            None => SecureChannel::initiate(send, recv, identity, target).await,
        }
    };
    let (server_connection, offer) = request_connection(endpoint, server, target).await?;
    let direct = async {
        let direct = connect_direct(endpoint, offer.host, offer.token, DIRECT_ATTEMPT).await?;
        let channel = secure(direct.send, direct.recv).await?;
        Ok((channel, Path::Direct, LinkMonitor(direct.connection)))
    };
    let relay = async {
        let (send, recv) =
            join_relay(&server_connection, offer.token, RelayRole::Controller).await?;
        let channel = secure(send, recv).await?;
        Ok((channel, Path::Relay, LinkMonitor(server_connection.clone())))
    };
    match route {
        Route::Automatic => first_answer(direct, relay).await,
        Route::RelayOnly => relay.await,
    }
    .map_err(SessionError::from)
}

fn is_final(error: &NetError) -> bool {
    matches!(error, NetError::Core(_))
}

async fn first_answer<T>(
    direct: impl Future<Output = Result<T, NetError>>,
    relay: impl Future<Output = Result<T, NetError>>,
) -> Result<T, NetError> {
    tokio::pin!(direct, relay);
    match timeout(DIRECT_HEAD_START, &mut direct).await {
        Ok(Err(error)) if !is_final(&error) => return relay.await,
        Ok(answer) => return answer,
        Err(_) => {}
    }
    tokio::select! {
        answer = &mut direct => match answer {
            Err(error) if !is_final(&error) => relay.await,
            answer => answer,
        },
        answer = &mut relay => match answer {
            Err(error) if !is_final(&error) => direct.await.map_err(|_| error),
            answer => answer,
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostStatus {
    Connecting,
    Online { observed: SocketAddr },
    Offline { reason: String },
}

pub struct HostService {
    status: watch::Receiver<HostStatus>,
    task: JoinHandle<()>,
}

impl HostService {
    pub fn start(
        endpoint: Endpoint,
        server: ServerAddress,
        identity: Arc<Identity>,
        settings: Arc<HostSettings>,
    ) -> Self {
        let (status_sender, status) = watch::channel(HostStatus::Connecting);
        let task = tokio::spawn(run_host(
            endpoint,
            server,
            identity,
            settings,
            status_sender,
        ));
        Self { status, task }
    }

    pub fn status(&self) -> watch::Receiver<HostStatus> {
        self.status.clone()
    }

    pub fn stop(&self) {
        self.task.abort();
    }
}

impl Drop for HostService {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run_host(
    endpoint: Endpoint,
    server: ServerAddress,
    identity: Arc<Identity>,
    settings: Arc<HostSettings>,
    status: watch::Sender<HostStatus>,
) {
    let acceptor = Arc::new(DirectAcceptor::spawn(endpoint.clone()));
    let mut backoff = RECONNECT_MIN;
    loop {
        status.send_replace(HostStatus::Connecting);
        let mut registration = match HostRegistration::register(&endpoint, &server, &identity).await
        {
            Ok(registration) => registration,
            Err(error) => {
                status.send_replace(HostStatus::Offline {
                    reason: error.to_string(),
                });
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(RECONNECT_MAX);
                continue;
            }
        };
        backoff = RECONNECT_MIN;
        status.send_replace(HostStatus::Online {
            observed: registration.observed_address(),
        });
        let reason = loop {
            match registration.next_request().await {
                Ok(request) => {
                    let context = RequestContext {
                        endpoint: endpoint.clone(),
                        server_connection: registration.server_connection().clone(),
                        acceptor: Arc::clone(&acceptor),
                        identity: Arc::clone(&identity),
                        settings: Arc::clone(&settings),
                    };
                    tokio::spawn(handle_request(context, request));
                }
                Err(error) => break error.to_string(),
            }
        };
        status.send_replace(HostStatus::Offline { reason });
        tokio::time::sleep(backoff).await;
    }
}

struct RequestContext {
    endpoint: Endpoint,
    server_connection: quinn::Connection,
    acceptor: Arc<DirectAcceptor>,
    identity: Arc<Identity>,
    settings: Arc<HostSettings>,
}

async fn handle_request(context: RequestContext, request: IncomingRequest) {
    let waiting = context.acceptor.expect(request.token);
    let _ = punch(&context.endpoint, request.controller);
    let direct = async {
        let streams = timeout(DIRECT_WAIT, waiting).await.ok()?.ok()?;
        Some((streams.send, streams.recv, streams.connection))
    };
    let relay = async {
        join_relay(&context.server_connection, request.token, RelayRole::Host)
            .await
            .ok()
            .map(|(send, recv)| (send, recv, context.server_connection.clone()))
    };
    tokio::pin!(direct, relay);
    let streams = tokio::select! {
        Some(streams) = &mut direct => Some(streams),
        Some(streams) = &mut relay => Some(streams),
        else => None,
    };
    context.acceptor.cancel(&request.token);
    let Some((send, recv, connection)) = streams else {
        return;
    };
    let Ok(channel) = SecureChannel::respond(send, recv, &context.identity).await else {
        return;
    };
    let _ = serve(channel, connection, &context.settings).await;
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use stadesk_core::CoreError;

    use super::*;

    async fn after<T>(milliseconds: u64, answer: T) -> T {
        tokio::time::sleep(Duration::from_millis(milliseconds)).await;
        answer
    }

    fn identity_mismatch() -> NetError {
        NetError::Core(CoreError::IdentityMismatch)
    }

    #[tokio::test]
    async fn a_working_direct_path_never_touches_the_relay() {
        let relay = async { panic!("the relay was used") };
        assert_eq!(first_answer(after(20, Ok(1)), relay).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_refused_direct_path_starts_the_relay_at_once() {
        let begun = std::time::Instant::now();
        let direct = after(1, Err(NetError::Timeout));
        assert_eq!(first_answer(direct, after(1, Ok(2))).await.unwrap(), 2);
        assert!(begun.elapsed() < DIRECT_HEAD_START);
    }

    #[tokio::test]
    async fn the_path_the_host_answers_wins_the_race() {
        let head_start = DIRECT_HEAD_START.as_millis() as u64;
        assert_eq!(first_answer(pending(), after(1, Ok(2))).await.unwrap(), 2);
        let late_direct = after(head_start + 50, Ok(1));
        assert_eq!(first_answer(late_direct, pending()).await.unwrap(), 1);
        let late_direct = after(head_start + 50, Ok(1));
        let relay = after(1, Err(NetError::RelayRejected));
        assert_eq!(first_answer(late_direct, relay).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_wrong_identity_ends_the_attempt_instead_of_trying_the_other_path() {
        let relay = async { panic!("the relay was used") };
        let direct = after(1, Err::<i32, _>(identity_mismatch()));
        assert!(matches!(
            first_answer(direct, relay).await,
            Err(NetError::Core(_))
        ));
    }
}
