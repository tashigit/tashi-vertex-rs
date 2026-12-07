//! Fast lane: signed status sent straight to the other nodes, outside consensus.
//!
//! Status that only needs its newest value, such as position or liveness, does not need an
//! agreed order. Each message is signed with the node's Vertex secret key and sent as one UDP
//! datagram to every other node in the address book. A receiver checks the signature against the
//! sender's public key and keeps only the newest message from each sender. Messages are not
//! retransmitted, stored or ordered between senders.
//!
//! Each node's lane listens on its own port from the address book plus a fixed offset, and sends
//! to every other node's address with the same offset added. Every node must use the same offset.

use std::ffi::c_void;
use std::future::Future;
use std::mem::MaybeUninit;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task;

use crate::error::TVResult;
use crate::ptr::Pointer;
use crate::{Context, KeyPublic, KeySecret, Peers};

/// The largest payload one fast lane message carries, in bytes.
pub const FAST_LANE_MAX_PAYLOAD: usize = 1200;

type TVFastLane = c_void;

/// A fast lane for this node. Dropping it stops the lane.
pub struct FastLane {
    handle: Pointer<TVFastLane>,
}

/// One status message received on the fast lane.
#[derive(Clone)]
pub struct FastMessage {
    /// The sender's public key, as listed in the address book.
    pub sender: KeyPublic,
    /// The sender's sequence number; a higher number is newer.
    pub seq: u64,
    /// When the sender sent the message, in milliseconds since the Unix epoch, by the sender's
    /// clock.
    pub sent_ms: u64,
    /// The payload.
    pub data: Vec<u8>,
}

impl FastLane {
    /// Starts a fast lane for this node.
    ///
    /// `peers` is the address book the engine is started with and must contain this node. It is
    /// only read, so it can still be passed to [`crate::Engine::start`] afterwards. `port_offset`
    /// is added to each node's port to get its fast lane port, for example 1000.
    pub fn start(
        context: &Context,
        secret: &KeySecret,
        peers: &Peers,
        port_offset: u16,
    ) -> crate::Result<Self> {
        let mut handle = MaybeUninit::<Pointer<TVFastLane>>::uninit();

        unsafe {
            tv_fast_lane_start(
                context.handle.as_ptr().cast(),
                secret,
                peers.handle.as_ptr().cast(),
                port_offset,
                handle.as_mut_ptr(),
            )
        }
        .ok()?;

        // SAFE: tv_fast_lane_start returns ok only if the handle is initialized
        Ok(Self {
            handle: unsafe { handle.assume_init() },
        })
    }

    /// Signs `data` and sends it to every other node.
    ///
    /// At most [`FAST_LANE_MAX_PAYLOAD`] bytes. Delivery is not confirmed; a message that is lost
    /// is replaced by the next one.
    pub fn send(&self, data: &[u8]) -> crate::Result<()> {
        unsafe { tv_fast_lane_send(self.handle.as_ptr(), data.as_ptr(), data.len()) }.ok()
    }

    /// Waits for the next status message from another node.
    pub fn recv(&self) -> impl Future<Output = crate::Result<FastMessage>> + '_ {
        FastLaneRecv {
            lane: self,
            shared: Arc::new(Mutex::new(Shared::default())),
            invoked: false,
        }
    }
}

#[derive(Default)]
struct Shared {
    result: Option<crate::Result<FastMessage>>,
    waker: Option<task::Waker>,
}

struct FastLaneRecv<'l> {
    lane: &'l FastLane,
    shared: Arc<Mutex<Shared>>,
    invoked: bool,
}

extern "C" fn on_message(
    result: TVResult,
    sender: *const KeyPublic,
    seq: u64,
    sent_ms: u64,
    data: *const u8,
    len: usize,
    user_data: *mut c_void,
) {
    // SAFE: user_data is the Arc handed over in poll, released exactly once here
    let shared = unsafe { Arc::from_raw(user_data as *const Mutex<Shared>) };

    let message = result.ok().map(|()| FastMessage {
        // SAFE: on success the sender and payload are valid for the duration of the callback
        sender: unsafe { *sender },
        seq,
        sent_ms,
        data: if len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(data, len) }.to_vec()
        },
    });

    let mut shared = shared.lock().unwrap_or_else(|e| e.into_inner());
    shared.result = Some(message);
    if let Some(waker) = shared.waker.take() {
        waker.wake();
    }
}

impl Future for FastLaneRecv<'_> {
    type Output = crate::Result<FastMessage>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut task::Context<'_>) -> task::Poll<Self::Output> {
        {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(result) = shared.result.take() {
                return task::Poll::Ready(result);
            }
            shared.waker = Some(cx.waker().clone());
        }

        if !self.invoked {
            self.invoked = true;
            let user_data = Arc::into_raw(self.shared.clone()) as *mut c_void;

            let res =
                unsafe { tv_fast_lane_recv(self.lane.handle.as_ptr(), on_message, user_data) };
            if let Err(error) = res.ok() {
                // The callback will not run, so release its reference here.
                drop(unsafe { Arc::from_raw(user_data as *const Mutex<Shared>) });
                return task::Poll::Ready(Err(error));
            }
        }

        task::Poll::Pending
    }
}

type RecvCallback = extern "C" fn(
    result: TVResult,
    sender: *const KeyPublic,
    seq: u64,
    sent_ms: u64,
    data: *const u8,
    len: usize,
    user_data: *mut c_void,
);

unsafe extern "C" {
    fn tv_fast_lane_start(
        context: *const c_void,
        secret: *const KeySecret,
        peers: *const c_void,
        port_offset: u16,
        lane: *mut Pointer<TVFastLane>,
    ) -> TVResult;

    fn tv_fast_lane_send(lane: *const TVFastLane, data: *const u8, len: usize) -> TVResult;

    fn tv_fast_lane_recv(
        lane: *const TVFastLane,
        callback: RecvCallback,
        user_data: *mut c_void,
    ) -> TVResult;
}
