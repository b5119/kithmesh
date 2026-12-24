//! Serves a screen that something else encodes (ADR 0019).
//!
//! On Android, Kotlin captures the screen with `MediaProjection` and encodes it
//! with `MediaCodec`, then pushes each H.264 buffer here. [`FrameHub`] keeps the
//! codec config and the frames since the last keyframe, and [`PhoneStreamService`]
//! hands them to viewers over `StreamService.RemoteControl`, the RPC the Linux
//! host already speaks, so `nexus-viewer` and the Android viewer work unchanged.
//!
//! Nothing here needs ffmpeg or PipeWire, so it builds and is tested on every
//! target. Input from viewers is queued for the phone only while the owner has
//! allowed control (ADR 0020); otherwise it is dropped.

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use nexus_proto::stream::v1::{stream_service_server::StreamService, InputEvent, VideoFrame};
use tokio::sync::broadcast;
use tokio_stream::Stream;
use tonic::{Request, Response, Status};

/// Frames a viewer may fall behind by before it skips to the next keyframe.
const LIVE_QUEUE_FRAMES: usize = 64;
/// Most frames kept since the last keyframe. A keyframe every 2 s at 30 fps is
/// 60; if the encoder stops sending keyframes the cache is dropped rather than
/// grown, and a joining viewer waits for the next one.
const MAX_CACHED_FRAMES: usize = 300;
/// Input events waiting for the phone; past this the oldest are dropped, so a
/// stalled phone never grows memory and the newest intent wins.
const MAX_QUEUED_INPUT: usize = 256;

#[derive(Clone)]
enum Event {
    Frame(Arc<VideoFrame>),
    /// Sharing ended; viewers' streams finish.
    Stop,
}

#[derive(Default)]
struct State {
    sharing: bool,
    /// SPS/PPS, prepended to every keyframe so any viewer can start on one.
    config: Vec<u8>,
    /// Frames since (and including) the last keyframe; empty until one arrives.
    gop: Vec<Arc<VideoFrame>>,
    seq: u64,
}

/// What a joining viewer gets: the cached group of pictures, then the live feed.
pub struct Subscription {
    pub backlog: Vec<Arc<VideoFrame>>,
    live: broadcast::Receiver<Event>,
}

/// Where the encoder's output lands and viewers read it from.
pub struct FrameHub {
    state: Mutex<State>,
    tx: broadcast::Sender<Event>,
    /// Whether the owner has allowed viewers to control the device (ADR 0020).
    /// Off unless switched on; input is dropped while off.
    control: AtomicBool,
    input: Mutex<VecDeque<InputEvent>>,
    input_ready: Condvar,
}

impl Default for FrameHub {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(LIVE_QUEUE_FRAMES);
        Self {
            state: Mutex::new(State::default()),
            tx,
            control: AtomicBool::new(false),
            input: Mutex::new(VecDeque::new()),
            input_ready: Condvar::new(),
        }
    }

    /// Capture started (`true`) or ended (`false`). Ending drops the cache and
    /// finishes every viewer's stream.
    pub fn set_sharing(&self, on: bool) {
        let mut s = self.state.lock().unwrap();
        if s.sharing == on {
            return;
        }
        s.sharing = on;
        // Control never outlives, or carries over to, a share: the owner turns it
        // on again each time.
        self.set_control(false);
        if !on {
            s.gop.clear();
            s.config.clear();
            let _ = self.tx.send(Event::Stop);
        }
    }

    /// Allow (or stop allowing) viewers to control the device. Turning it off
    /// also discards anything queued.
    pub fn set_control(&self, allowed: bool) {
        self.control.store(allowed, Ordering::SeqCst);
        if !allowed {
            self.input.lock().unwrap().clear();
        }
    }

    pub fn control_allowed(&self) -> bool {
        self.control.load(Ordering::SeqCst)
    }

    /// A viewer's input. Dropped unless sharing and control are both on.
    pub fn push_input(&self, ev: InputEvent) {
        if !self.control_allowed() || !self.is_sharing() {
            return;
        }
        let mut q = self.input.lock().unwrap();
        if q.len() >= MAX_QUEUED_INPUT {
            q.pop_front();
        }
        q.push_back(ev);
        self.input_ready.notify_one();
    }

    /// The next event for the phone, waiting up to `timeout`. Blocks the calling
    /// thread, so it belongs on a dedicated one.
    pub fn next_input(&self, timeout: Duration) -> Option<InputEvent> {
        let mut q = self.input.lock().unwrap();
        if q.is_empty() {
            q = self.input_ready.wait_timeout(q, timeout).unwrap().0;
        }
        q.pop_front()
    }

    pub fn is_sharing(&self) -> bool {
        self.state.lock().unwrap().sharing
    }

    /// The encoder's codec config (SPS/PPS in Annex-B). Sent with each keyframe.
    pub fn push_config(&self, config: &[u8]) {
        self.state.lock().unwrap().config = config.to_vec();
    }

    /// One encoded frame. Dropped if nobody is sharing.
    pub fn push_frame(&self, data: &[u8], keyframe: bool, width: u32, height: u32, ts_ms: u64) {
        let mut s = self.state.lock().unwrap();
        if !s.sharing || data.is_empty() {
            return;
        }
        // A delta frame is useless until a keyframe has been seen.
        if !keyframe && s.gop.is_empty() {
            return;
        }
        s.seq += 1;
        let mut bytes = Vec::with_capacity(s.config.len() + data.len());
        if keyframe {
            bytes.extend_from_slice(&s.config);
        }
        bytes.extend_from_slice(data);
        let frame = Arc::new(VideoFrame {
            sequence: s.seq,
            timestamp_ms: ts_ms,
            width,
            height,
            data: bytes,
            keyframe,
            capture_latency_us: 0,
            encode_latency_us: 0,
        });
        if keyframe || s.gop.len() >= MAX_CACHED_FRAMES {
            s.gop.clear();
        }
        // After an overflow the cache stays empty until the next keyframe.
        if keyframe || !s.gop.is_empty() {
            s.gop.push(frame.clone());
        }
        let _ = self.tx.send(Event::Frame(frame));
    }

    /// `None` when nobody is sharing.
    pub fn subscribe(&self) -> Option<Subscription> {
        // Take the cache and subscribe under one lock so no frame falls between.
        let s = self.state.lock().unwrap();
        if !s.sharing {
            return None;
        }
        Some(Subscription {
            backlog: s.gop.clone(),
            live: self.tx.subscribe(),
        })
    }
}

impl Subscription {
    /// The next frame to send, or `None` when sharing ended. After falling
    /// behind, deltas are skipped until a keyframe so the picture never breaks.
    pub async fn next(&mut self, awaiting_keyframe: &mut bool) -> Option<Arc<VideoFrame>> {
        loop {
            match self.live.recv().await {
                Ok(Event::Frame(f)) => {
                    if *awaiting_keyframe && !f.keyframe {
                        continue;
                    }
                    *awaiting_keyframe = false;
                    return Some(f);
                }
                Ok(Event::Stop) | Err(broadcast::error::RecvError::Closed) => return None,
                Err(broadcast::error::RecvError::Lagged(_)) => *awaiting_keyframe = true,
            }
        }
    }
}

/// `StreamService` for a phone: video out, input ignored.
pub struct PhoneStreamService {
    hub: Arc<FrameHub>,
}

impl PhoneStreamService {
    pub fn new(hub: Arc<FrameHub>) -> Self {
        Self { hub }
    }
}

type FrameStream = Pin<Box<dyn Stream<Item = Result<VideoFrame, Status>> + Send>>;

#[tonic::async_trait]
impl StreamService for PhoneStreamService {
    type RemoteControlStream = FrameStream;

    async fn remote_control(
        &self,
        request: Request<tonic::Streaming<InputEvent>>,
    ) -> Result<Response<Self::RemoteControlStream>, Status> {
        let Some(mut sub) = self.hub.subscribe() else {
            return Err(Status::failed_precondition(
                "the phone is not sharing its screen",
            ));
        };
        // Input goes to the phone only while the owner allows control; otherwise it
        // is read and dropped so the client's send side never blocks.
        let mut input = request.into_inner();
        let hub = self.hub.clone();
        tokio::spawn(async move {
            while let Ok(Some(ev)) = input.message().await {
                hub.push_input(ev);
            }
        });

        let out = async_stream::stream! {
            let backlog = std::mem::take(&mut sub.backlog);
            for f in backlog {
                yield Ok((*f).clone());
            }
            let mut awaiting_keyframe = false;
            while let Some(f) = sub.next(&mut awaiting_keyframe).await {
                yield Ok((*f).clone());
            }
        };
        Ok(Response::new(Box::pin(out)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub() -> FrameHub {
        let h = FrameHub::new();
        h.set_sharing(true);
        h.push_config(&[0, 0, 0, 1, 0x67]);
        h
    }

    #[test]
    fn nobody_can_join_while_not_sharing() {
        assert!(FrameHub::new().subscribe().is_none());
    }

    #[test]
    fn a_delta_before_any_keyframe_is_dropped() {
        let h = hub();
        h.push_frame(&[1], false, 10, 10, 0);
        assert!(h.subscribe().unwrap().backlog.is_empty());
    }

    #[test]
    fn a_keyframe_carries_the_codec_config_and_a_delta_does_not() {
        let h = hub();
        h.push_frame(&[9], true, 10, 10, 0);
        h.push_frame(&[8], false, 10, 10, 33);
        let b = h.subscribe().unwrap().backlog;
        assert_eq!(b[0].data, vec![0, 0, 0, 1, 0x67, 9]);
        assert_eq!(b[1].data, vec![8]);
        assert!(b[0].keyframe && !b[1].keyframe);
        assert_eq!((b[0].sequence, b[1].sequence), (1, 2));
    }

    #[test]
    fn a_new_keyframe_starts_a_new_cache() {
        let h = hub();
        h.push_frame(&[1], true, 10, 10, 0);
        h.push_frame(&[2], false, 10, 10, 1);
        h.push_frame(&[3], true, 10, 10, 2);
        assert_eq!(h.subscribe().unwrap().backlog.len(), 1);
    }

    #[test]
    fn the_cache_is_bounded() {
        let h = hub();
        h.push_frame(&[1], true, 10, 10, 0);
        for i in 0..(MAX_CACHED_FRAMES + 20) {
            h.push_frame(&[2], false, 10, 10, i as u64);
        }
        assert!(h.subscribe().unwrap().backlog.len() <= MAX_CACHED_FRAMES);
        // A viewer joining now waits for the next keyframe rather than get deltas.
        assert!(h.subscribe().unwrap().backlog.is_empty());
    }

    #[tokio::test]
    async fn a_viewer_that_falls_behind_resumes_at_a_keyframe() {
        let h = hub();
        h.push_frame(&[1], true, 10, 10, 0);
        let mut sub = h.subscribe().unwrap();
        for i in 0..(LIVE_QUEUE_FRAMES + 10) {
            h.push_frame(&[2], false, 10, 10, i as u64);
        }
        h.push_frame(&[7], true, 10, 10, 999);
        let mut waiting = false;
        let f = sub.next(&mut waiting).await.unwrap();
        assert!(f.keyframe, "a lagging viewer must not be handed a delta");
    }

    fn key(code: u32) -> InputEvent {
        InputEvent {
            key_code: code,
            ..Default::default()
        }
    }

    #[test]
    fn input_is_dropped_until_control_is_allowed() {
        let h = hub();
        h.push_input(key(1));
        assert!(h.next_input(Duration::from_millis(5)).is_none());
        h.set_control(true);
        h.push_input(key(2));
        assert_eq!(h.next_input(Duration::from_millis(5)).unwrap().key_code, 2);
    }

    #[test]
    fn turning_control_off_discards_what_was_queued() {
        let h = hub();
        h.set_control(true);
        h.push_input(key(1));
        h.set_control(false);
        h.set_control(true);
        assert!(h.next_input(Duration::from_millis(5)).is_none());
    }

    #[test]
    fn control_does_not_carry_over_to_a_new_share() {
        let h = hub();
        h.set_control(true);
        h.set_sharing(false);
        h.set_sharing(true);
        assert!(!h.control_allowed());
    }

    #[test]
    fn the_input_queue_is_bounded_and_keeps_the_newest() {
        let h = hub();
        h.set_control(true);
        for i in 0..(MAX_QUEUED_INPUT as u32 + 10) {
            h.push_input(key(i));
        }
        assert_eq!(h.next_input(Duration::from_millis(5)).unwrap().key_code, 10);
    }

    #[tokio::test]
    async fn stopping_ends_the_stream() {
        let h = hub();
        let mut sub = h.subscribe().unwrap();
        h.set_sharing(false);
        let mut waiting = false;
        assert!(sub.next(&mut waiting).await.is_none());
        assert!(!h.is_sharing());
        assert!(h.subscribe().is_none());
    }
}

#[cfg(test)]
mod grpc_tests {
    use super::*;
    use nexus_proto::stream::v1::{
        stream_service_client::StreamServiceClient, stream_service_server::StreamServiceServer,
    };

    async fn serve(hub: Arc<FrameHub>) -> StreamServiceClient<tonic::transport::Channel> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(StreamServiceServer::new(PhoneStreamService::new(hub)))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        StreamServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn refuses_a_viewer_while_not_sharing() {
        let mut c = serve(Arc::new(FrameHub::new())).await;
        let err = c
            .remote_control(tokio_stream::empty::<InputEvent>())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn a_viewer_gets_the_cached_keyframe_then_live_frames() {
        let hub = Arc::new(FrameHub::new());
        hub.set_sharing(true);
        hub.push_config(&[0, 0, 0, 1, 0x67]);
        hub.push_frame(&[1], true, 640, 480, 0);
        let mut c = serve(hub.clone()).await;
        let (_keep_open, rx) = tokio::sync::mpsc::channel::<InputEvent>(1);
        let mut stream = c
            .remote_control(tokio_stream::wrappers::ReceiverStream::new(rx))
            .await
            .unwrap()
            .into_inner();

        let first = stream.message().await.unwrap().unwrap();
        assert!(first.keyframe);
        assert_eq!((first.width, first.height), (640, 480));
        assert_eq!(first.data, vec![0, 0, 0, 1, 0x67, 1]);

        hub.push_frame(&[2], false, 640, 480, 33);
        let second = stream.message().await.unwrap().unwrap();
        assert!(!second.keyframe);
        assert_eq!(second.data, vec![2]);

        hub.set_sharing(false);
        assert!(stream.message().await.unwrap().is_none());
    }
}
