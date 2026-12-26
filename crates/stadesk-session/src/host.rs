use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use stadesk_core::{AccessDecision, AccessGate, AccessResponse, PublicIdentity, StaDeskId};
use stadesk_desktop::DesktopError;
use stadesk_net::{
    LinkGauge, SecureChannel, SecureReceiver, SecureSender, SendWindow, WINDOW_INTERVAL,
    WriteActivity,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::error::SessionError;
use crate::input_queue::{InputCommand, InputQueue};
use crate::keyframe_demand::{KeyframeDemand, RequestReader};
use crate::message::{ByeReason, CODEC_VP9, ControllerMessage, HostMessage};
use crate::pipeline::{Encoded, Pipeline};
use crate::source::{DesktopProvider, InputSink};

const ACCESS_TIMEOUT: Duration = Duration::from_secs(30);
const PROMPT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_ACCESS_ATTEMPTS: u32 = 3;
const CAPTURE_POLL: Duration = Duration::from_millis(100);
const HOLD_STEP: Duration = Duration::from_millis(10);

pub type Approval = Pin<Box<dyn Future<Output = bool> + Send>>;

pub trait HostDelegate: Send + Sync + 'static {
    fn approve(&self, peer: &PublicIdentity) -> Approval;

    fn session_started(&self, _peer: StaDeskId, _input: Result<(), DesktopError>) {}

    fn session_ended(&self, _peer: StaDeskId, _reason: ByeReason) {}
}

pub struct HostSettings {
    pub gate: Arc<Mutex<AccessGate>>,
    pub provider: Arc<dyn DesktopProvider>,
    pub delegate: Arc<dyn HostDelegate>,
}

async fn send_message(
    sender: &mut SecureSender,
    message: &HostMessage,
) -> Result<(), SessionError> {
    Ok(sender.send(&message.encode()).await?)
}

async fn receive_message(
    receiver: &mut SecureReceiver,
) -> Result<Option<ControllerMessage>, SessionError> {
    match receiver.receive().await? {
        Some(bytes) => Ok(Some(ControllerMessage::decode(&bytes)?)),
        None => Ok(None),
    }
}

async fn evaluate(
    gate: &Arc<Mutex<AccessGate>>,
    peer: &PublicIdentity,
    request: stadesk_core::AccessRequest,
) -> Result<AccessDecision, SessionError> {
    let gate = Arc::clone(gate);
    let peer = peer.clone();
    tokio::task::spawn_blocking(move || {
        gate.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .evaluate(&peer, &request, Instant::now())
    })
    .await
    .map_err(|_| SessionError::Internal)?
    .map_err(SessionError::from)
}

async fn authorize(
    sender: &mut SecureSender,
    receiver: &mut SecureReceiver,
    peer: &PublicIdentity,
    settings: &HostSettings,
) -> Result<bool, SessionError> {
    for _ in 0..MAX_ACCESS_ATTEMPTS {
        let message = timeout(ACCESS_TIMEOUT, receive_message(receiver))
            .await??
            .ok_or(SessionError::Closed)?;
        let ControllerMessage::AccessRequest(request) = message else {
            return Err(SessionError::Protocol);
        };
        let decision = evaluate(&settings.gate, peer, request).await?;
        match decision {
            AccessDecision::Granted(_) => {
                send_message(
                    sender,
                    &HostMessage::AccessResponse(AccessResponse::Granted),
                )
                .await?;
                return Ok(true);
            }
            AccessDecision::AwaitPrompt => {
                send_message(
                    sender,
                    &HostMessage::AccessResponse(AccessResponse::PendingApproval),
                )
                .await?;
                let approved = timeout(PROMPT_TIMEOUT, settings.delegate.approve(peer))
                    .await
                    .unwrap_or(false);
                let response = if approved {
                    AccessResponse::Granted
                } else {
                    AccessResponse::Denied
                };
                send_message(sender, &HostMessage::AccessResponse(response)).await?;
                return Ok(approved);
            }
            AccessDecision::WrongPassword | AccessDecision::PasswordRequired => {
                send_message(sender, &HostMessage::AccessResponse(decision.response())).await?;
            }
            AccessDecision::LockedOut { .. } | AccessDecision::Denied => {
                send_message(sender, &HostMessage::AccessResponse(decision.response())).await?;
                return Ok(false);
            }
        }
    }
    Ok(false)
}

fn run_input(sink: Box<dyn InputSink>, commands: &InputQueue) {
    let mut sink = sink;
    while let Some(command) = commands.pop() {
        match command {
            InputCommand::Event(event) => {
                let _ = sink.inject(event);
            }
            InputCommand::Resize(width, height) => sink.resize(width, height),
        }
    }
}

struct CaptureLinks {
    frames: mpsc::Sender<Vec<HostMessage>>,
    stop: Arc<AtomicBool>,
    keyframe: Arc<KeyframeDemand>,
    input: Arc<InputQueue>,
    input_status: tokio::sync::oneshot::Sender<Result<(), DesktopError>>,
}

fn stream_messages(encoded: Encoded) -> Vec<HostMessage> {
    let start = encoded
        .resized
        .map(|(width, height)| HostMessage::StreamStart {
            codec: CODEC_VP9,
            width,
            height,
        });
    let packets = encoded
        .packets
        .into_iter()
        .map(|packet| HostMessage::VideoFrame {
            timestamp_ms: packet.timestamp_ms,
            keyframe: packet.keyframe,
            data: packet.data,
        });
    start.into_iter().chain(packets).collect()
}

fn run_capture(
    provider: Arc<dyn DesktopProvider>,
    links: CaptureLinks,
    mut gauge: LinkGauge,
    runtime: &tokio::runtime::Handle,
) -> ByeReason {
    let CaptureLinks {
        frames,
        stop,
        keyframe,
        input,
        input_status,
    } = links;
    let opened = match provider.open() {
        Ok(opened) => opened,
        Err(error) => {
            let _ = input_status.send(Err(error));
            return ByeReason::CaptureFailed;
        }
    };
    let mut source = opened.frames;
    let input_thread = match opened.input {
        Ok(sink) => {
            let _ = input_status.send(Ok(()));
            let commands = Arc::clone(&input);
            std::thread::Builder::new()
                .name("stadesk-input".to_owned())
                .spawn(move || run_input(sink, &commands))
                .ok()
        }
        Err(error) => {
            let _ = input_status.send(Err(error));
            input.close();
            None
        }
    };
    let started = Instant::now();
    let mut pipeline = Pipeline::new(started);
    let reason = loop {
        if stop.load(Ordering::Acquire) {
            break ByeReason::Normal;
        }
        let waiting = Instant::now();
        let hold = gauge.hold(waiting);
        if !hold.is_zero() {
            std::thread::sleep(hold.min(HOLD_STEP));
            pipeline.held_for(waiting.elapsed());
            continue;
        }
        let slot = runtime.block_on(async { timeout(CAPTURE_POLL, frames.reserve()).await });
        pipeline.blocked_for(waiting.elapsed());
        let slot = match slot {
            Ok(Ok(slot)) => slot,
            Ok(Err(_)) => break ByeReason::Normal,
            Err(_) => continue,
        };
        let pause = pipeline.pause(Instant::now());
        if !pause.is_zero() {
            std::thread::sleep(pause.min(CAPTURE_POLL));
            if pause > CAPTURE_POLL {
                continue;
            }
        }
        let frame = match source.next_frame(pipeline.poll_interval(CAPTURE_POLL)) {
            Ok(frame) => frame,
            Err(_) => break ByeReason::CaptureFailed,
        };
        if keyframe.wanted() && pipeline.declines_keyframe(Instant::now()) {
            keyframe.satisfied();
        }
        let keyframe_wanted = keyframe.wanted();
        pipeline.set_viewer_recovers(keyframe.viewer_recovers());
        let timestamp = started.elapsed().as_millis() as i64;
        let encoded = match frame {
            Some(frame) => pipeline.changed(frame, timestamp, keyframe_wanted),
            None => pipeline.unchanged(timestamp, keyframe_wanted),
        };
        let encoded = match encoded {
            Ok(Some(encoded)) => encoded,
            Ok(None) => continue,
            Err(_) => break ByeReason::CaptureFailed,
        };
        if encoded.packets.iter().any(|packet| packet.keyframe) {
            keyframe.satisfied();
        }
        if let Some((width, height)) = encoded.resized {
            input.push(InputCommand::Resize(width, height));
        }
        slot.send(stream_messages(encoded));
        gauge.sent(Instant::now());
    };
    input.close();
    drop(source);
    if let Some(thread) = input_thread {
        let _ = thread.join();
    }
    reason
}

pub async fn serve(
    channel: SecureChannel,
    connection: quinn::Connection,
    settings: &HostSettings,
) -> Result<ByeReason, SessionError> {
    let peer = channel.peer().clone();
    let peer_id = peer.id();
    let (mut sender, mut receiver) = channel.split();
    if !authorize(&mut sender, &mut receiver, &peer, settings).await? {
        let _ = send_message(&mut sender, &HostMessage::Bye(ByeReason::AccessDenied)).await;
        let _ = sender.close().await;
        return Ok(ByeReason::AccessDenied);
    }

    let (frame_sender, mut frame_receiver) = mpsc::channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let keyframe = Arc::new(KeyframeDemand::new());
    let input = Arc::new(InputQueue::default());
    let (status_sender, status_receiver) = tokio::sync::oneshot::channel();
    let links = CaptureLinks {
        frames: frame_sender,
        stop: Arc::clone(&stop),
        keyframe: Arc::clone(&keyframe),
        input: Arc::clone(&input),
        input_status: status_sender,
    };
    let provider = Arc::clone(&settings.provider);
    let runtime = tokio::runtime::Handle::current();
    let gauge = LinkGauge::new(connection.clone());
    let capture =
        tokio::task::spawn_blocking(move || run_capture(provider, links, gauge, &runtime));
    let input_status = status_receiver.await.unwrap_or(Err(DesktopError::Stopped(
        "the capture thread ended before opening the desktop".to_owned(),
    )));
    settings.delegate.session_started(peer_id, input_status);

    let activity = WriteActivity::default();
    let outgoing = async {
        while let Some(messages) = frame_receiver.recv().await {
            for message in &messages {
                activity.during(send_message(&mut sender, message)).await?;
            }
        }
        Ok::<(), SessionError>(())
    };
    let fitting = async {
        let mut window = SendWindow::new(connection.clone());
        loop {
            window.fit(Instant::now(), &activity);
            tokio::time::sleep(WINDOW_INTERVAL).await;
        }
    };
    let incoming = async {
        let mut requests = RequestReader::default();
        loop {
            match receive_message(&mut receiver).await? {
                Some(ControllerMessage::Input(event)) => {
                    requests.other_message();
                    if !input.push(InputCommand::Event(event)) {
                        return Err(SessionError::Protocol);
                    }
                }
                Some(ControllerMessage::KeyframeRequest) => {
                    requests.request(Instant::now(), &keyframe);
                }
                Some(ControllerMessage::Bye) | None => return Ok::<(), SessionError>(()),
                Some(ControllerMessage::AccessRequest(_)) => return Err(SessionError::Protocol),
            }
        }
    };
    let outcome = tokio::select! {
        result = outgoing => result,
        result = incoming => result,
        () = fitting => Ok(()),
    };
    stop.store(true, Ordering::Release);
    input.close();
    drop(frame_receiver);
    let capture_reason = capture.await.unwrap_or(ByeReason::CaptureFailed);
    let reason = match (&outcome, capture_reason) {
        (Err(SessionError::Protocol), _) => ByeReason::ProtocolError,
        (_, ByeReason::CaptureFailed) => ByeReason::CaptureFailed,
        _ => ByeReason::Normal,
    };
    let _ = send_message(&mut sender, &HostMessage::Bye(reason)).await;
    let _ = sender.close().await;
    settings.delegate.session_ended(peer_id, reason);
    match outcome {
        Ok(()) | Err(SessionError::Net(_)) => Ok(reason),
        Err(error) => Err(error),
    }
}
