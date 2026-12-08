//! Fast lane: signed status sent straight to the other nodes, outside consensus.
//!
//! Status that only needs its newest value, such as position or liveness, does not need an
//! agreed order. Each message is signed with the node's Vertex secret key and sent as one UDP
//! datagram to every other node in the address book. A receiver checks the signature against the
//! sender's public key and keeps only the newest message from each sender. Messages are not
//! retransmitted, stored or ordered between senders.
//!
//! Received messages are queued in the lane from the moment it starts until they are read, with
//! only the newest one kept per sender: a newer message from a sender replaces the one waiting
//! from it, so memory is bounded by the number of nodes.
//!
//! Each node's lane listens on its own port from the address book plus a fixed offset, and sends
//! to every other node's address with the same offset added. Every node must use the same offset.
//! The address book is read once, when the lane starts: nodes that join later are not sent to and
//! their messages are dropped.
//!
//! Each start of a lane picks a random boot id, and the sequence number counts up from 1 within
//! it, so nothing depends on the sender's clock. After a restart, the new boot is heard once the
//! previous boot has been quiet for 3 seconds, by the receiver's monotonic clock. Replayed
//! messages from old boots are rejected while the sender is live, that is while it sends at least
//! once every 3 seconds, so send more often than that. A lane that has just started
//! accepts the first valid message from each sender, which can be a recorded one, and so does a
//! lane whose sender has been silent for 3 seconds. If a stale value matters, check
//! [`FastMessage::sent_ms`].

use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::mem::MaybeUninit;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::Notify;

use crate::error::{Error, TVResult};
use crate::key_public::KEY_PUBLIC_DER_LENGTH;
use crate::ptr::Pointer;
use crate::{Context, KeyPublic, KeySecret, Peers};

/// The largest payload one fast lane message carries, in bytes.
pub const FAST_LANE_MAX_PAYLOAD: usize = 1200;

type TVFastLane = c_void;

/// A fast lane for this node. Dropping it stops the lane.
///
/// A lane does not borrow the [`Context`] it was started on. Dropping the context first ends the
/// lane's subscription without waiting for the lane: once the waiting messages are read,
/// [`recv`](Self::recv) returns [`Error::MessageReceive`]. The lane can still be dropped safely
/// after that.
pub struct FastLane {
    // Dropped first: freeing the lane ends the subscription, which then releases its reference
    // to the inbox.
    handle: Pointer<TVFastLane>,
    inbox: Arc<Inbox>,
}

/// One status message received on the fast lane.
#[derive(Clone)]
pub struct FastMessage {
    /// The sender's public key, as listed in the address book.
    pub sender: KeyPublic,
    /// The sender's sequence number. It counts up from 1 each time the sender starts its lane.
    pub seq: u64,
    /// When the sender sent the message, in milliseconds since the Unix epoch, by the sender's
    /// clock. 0 if that clock was set before 1970.
    pub sent_ms: u64,
    /// The payload.
    pub data: Vec<u8>,
}

impl FastLane {
    /// Starts a fast lane for this node.
    ///
    /// `peers` is the address book the engine is started with and must contain this node. It is
    /// only read, so it can still be passed to [`crate::Engine::start`] afterwards. `port_offset`
    /// is added to each node's port to get its fast lane port, for example 1000. It must be larger
    /// than the range of Vertex ports used on any one host, so that no node's lane port is another
    /// node's Vertex port.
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
        let handle = unsafe { handle.assume_init() };

        // The subscription owns one reference to the inbox and releases it in its last call,
        // after the lane is freed.
        let inbox = Arc::new(Inbox::default());
        let user_data = Arc::into_raw(inbox.clone()) as *mut c_void;

        let res = unsafe { tv_fast_lane_subscribe(handle.as_ptr(), on_message, user_data) };
        if let Err(error) = res.ok() {
            // The callback will not run, so release its reference here.
            drop(unsafe { Arc::from_raw(user_data as *const Inbox) });
            return Err(error);
        }

        Ok(Self { handle, inbox })
    }

    /// Signs `data` and sends it to every other node.
    ///
    /// At most [`FAST_LANE_MAX_PAYLOAD`] bytes. Delivery is not confirmed; a message that is lost
    /// is replaced by the next one. Returns [`Error::Sign`] if the message could not be signed.
    pub fn send(&self, data: &[u8]) -> crate::Result<()> {
        unsafe { tv_fast_lane_send(self.handle.as_ptr(), data.as_ptr(), data.len()) }.ok()
    }

    /// Waits for the next status message from another node.
    ///
    /// Messages are queued from the moment the lane starts, so a message that arrives while
    /// nothing is waiting here is returned by the next call. Only the newest message per sender is
    /// kept; waiting messages are returned in the order their senders first had one waiting.
    ///
    /// This method is cancel safe. If the future is dropped before it completes, for example when
    /// another branch of `tokio::select!` wins or `tokio::time::timeout` expires, no message is
    /// taken and the next call returns it.
    ///
    /// Returns [`Error::MessageReceive`] once the waiting messages are read if the [`Context`] has
    /// been dropped.
    pub async fn recv(&self) -> crate::Result<FastMessage> {
        loop {
            // Registered before the inbox is checked, so a message put in between still wakes it.
            let mut notified = pin!(self.inbox.notify.notified());
            notified.as_mut().enable();

            {
                let mut state = self.inbox.state();
                if let Some(message) = state.take() {
                    return Ok(message);
                }
                if state.closed {
                    return Err(Error::MessageReceive);
                }
            }

            notified.await;
        }
    }
}

/// The sender's public key in DER form, used as the inbox key.
type SenderId = [u8; KEY_PUBLIC_DER_LENGTH];

/// Messages delivered by the engine and not read yet.
#[derive(Default)]
struct Inbox {
    state: Mutex<InboxState>,
    notify: Notify,
}

/// The newest message from each sender, in the order the senders first had one waiting.
#[derive(Default)]
struct InboxState {
    waiting: HashMap<SenderId, FastMessage>,
    order: VecDeque<SenderId>,
    /// Set when the subscription has ended.
    closed: bool,
}

impl Inbox {
    fn state(&self) -> MutexGuard<'_, InboxState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds `message`, replacing the one waiting from the same sender.
    fn put(&self, sender: SenderId, message: FastMessage) {
        {
            let mut state = self.state();
            if state.waiting.insert(sender, message).is_none() {
                state.order.push_back(sender);
            }
        }
        self.notify.notify_one();
    }

    fn close(&self) {
        self.state().closed = true;
        self.notify.notify_waiters();
    }
}

impl InboxState {
    fn take(&mut self) -> Option<FastMessage> {
        while let Some(sender) = self.order.pop_front() {
            if let Some(message) = self.waiting.remove(&sender) {
                return Some(message);
            }
        }
        None
    }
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
    let inbox = user_data as *const Inbox;

    if result.ok().is_err() {
        // The lane was freed and this is the last call: release the subscription's reference.
        // SAFE: user_data is the reference handed over in FastLane::start, released only here
        let inbox = unsafe { Arc::from_raw(inbox) };
        inbox.close();
        return;
    }

    // SAFE: the subscription's reference keeps the inbox alive until the last call
    let inbox = unsafe { &*inbox };

    // SAFE: on success the sender and payload are valid for the duration of the callback
    let sender = unsafe { *sender };
    let mut id = [0u8; KEY_PUBLIC_DER_LENGTH];
    if sender.to_der(&mut id).is_err() {
        return;
    }

    inbox.put(
        id,
        FastMessage {
            sender,
            seq,
            sent_ms,
            data: if len == 0 {
                Vec::new()
            } else {
                unsafe { std::slice::from_raw_parts(data, len) }.to_vec()
            },
        },
    );
}

type SubscribeCallback = extern "C" fn(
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

    fn tv_fast_lane_subscribe(
        lane: *const TVFastLane,
        callback: SubscribeCallback,
        user_data: *mut c_void,
    ) -> TVResult;
}
