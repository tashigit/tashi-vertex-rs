use std::ffi::{CString, c_char};
use std::mem::{self, MaybeUninit};
use std::os::raw::c_void;
use std::time::Duration;

use crate::context::TVContext;
use crate::error::TVResult;
use crate::key_public::KEY_PUBLIC_DER_LENGTH;
use crate::message::Message;
use crate::options::TVOptions;
use crate::peers::TVPeers;
use crate::ptr::Pointer;
use crate::socket::TVSocket;
use crate::transaction::TrySendError;
use crate::{Context, KeyPublic, KeySecret, Options, PeerCapabilities, Peers, Socket, Transaction};

/// Whether a node can currently finalize, as it sees it. See [`Engine::stall_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StallState {
    /// Nothing has finalized for the time set with
    /// [`Options::set_stall_after_ms`](crate::Options::set_stall_after_ms) and
    /// `reachable < needed`.
    pub stalled: bool,
    /// Creators heard from in the last 5 s, this node included.
    pub reachable: u32,
    /// Creators a quorum needs: more than two thirds of the creators in the graph.
    pub needed: u32,
}

/// Handle for the Tashi Vertex (TV) engine.
pub struct Engine {
    pub(crate) handle: Pointer<TVEngine>,
}

impl Engine {
    /// Starts the consensus engine.
    pub fn start(
        context: &Context,
        socket: Socket,
        options: Options,
        secret: &KeySecret,
        peers: Peers,
        joining_running_session: bool,
    ) -> crate::Result<Self> {
        let mut socket_ptr = socket.handle.as_ptr();
        let mut options_ptr = options.handle.as_ptr();
        let mut peers_ptr = peers.handle.as_ptr();

        // ownership of these pointers is transferred to the engine
        mem::forget(socket);
        mem::forget(options);
        mem::forget(peers);

        let mut handle = MaybeUninit::<Pointer<TVEngine>>::uninit();

        unsafe {
            tv_engine_start(
                context.handle.as_ptr(),
                &mut socket_ptr,
                &mut options_ptr,
                secret,
                &mut peers_ptr,
                handle.as_mut_ptr(),
                joining_running_session,
            )
        }
        .ok()?;

        let handle = unsafe { handle.assume_init() };

        Ok(Self { handle })
    }

    /// Listens for the next incoming message on the given engine.
    pub async fn recv_message(&self) -> crate::Result<Option<Message>> {
        Message::recv(self).await
    }

    /// Sends a transaction to the network.
    ///
    /// Does not block. When the engine's queue is full the transaction waits in memory until
    /// there is room. Transactions sent from one engine finalize in the order they were sent.
    pub fn send_transaction(&self, transaction: Transaction) -> crate::Result<()> {
        transaction.send(self)
    }

    /// Sends a transaction without waiting for room in the engine's queue.
    ///
    /// On an error the transaction comes back in the [`TrySendError`], so it can be sent again
    /// later. The error is [`Error::TransactionQueueFull`](crate::Error::TransactionQueueFull)
    /// when the queue is full while the session is finalizing, and
    /// [`Error::TransactionStalled`](crate::Error::TransactionStalled) when this node is
    /// stalled and the queue is full or a no-quorum transaction lifetime is set.
    /// [`Engine::send_transaction`] reports neither: it queues the transaction in memory until
    /// there is room.
    ///
    /// It also returns [`Error::TransactionQueueFull`](crate::Error::TransactionQueueFull) while
    /// transactions from [`Engine::send_transaction`] are still waiting for room, so it never
    /// overtakes them, and the two can be mixed without changing send order.
    pub fn try_send_transaction(&self, transaction: Transaction) -> Result<(), TrySendError> {
        transaction.try_send(self)
    }

    /// Whether this node is stalled, and the creator counts behind that.
    ///
    /// Does not block. The state is refreshed about once a second, and at once when the node
    /// becomes stalled or recovers. Both conditions are local to the node, so two nodes on the
    /// same side of a split can report slightly different counts for a moment.
    pub fn stall_state(&self) -> crate::Result<StallState> {
        let mut state = StallState::default();
        unsafe {
            tv_engine_get_stall_state(
                self.handle.as_ptr(),
                &mut state.stalled,
                &mut state.reachable,
                &mut state.needed,
            )
        }
        .ok()?;
        Ok(state)
    }

    /// How many application transactions this node has dropped since it started because they
    /// outlived the no-quorum transaction lifetime while it was stalled. Refreshed about once
    /// a second.
    pub fn expired_transactions(&self) -> crate::Result<u64> {
        let mut count = 0u64;
        unsafe { tv_engine_get_expired_transactions(self.handle.as_ptr(), &mut count) }.ok()?;
        Ok(count)
    }

    /// Returns the public keys of the current active voting creators
    /// (the live BFT quorum membership).
    pub fn active_creators(&self) -> crate::Result<Vec<KeyPublic>> {
        let mut capacity = 16;

        loop {
            let mut buffer = vec![0u8; capacity * KEY_PUBLIC_DER_LENGTH];
            let mut count = 0;

            unsafe {
                tv_engine_get_active_creators(
                    self.handle.as_ptr(),
                    buffer.as_mut_ptr(),
                    capacity,
                    &mut count,
                )
            }
            .ok()?;

            // count is the total number of active creators; if it exceeds the
            // capacity we passed, only the first `capacity` keys were written,
            // so retry with a buffer large enough for all of them
            if count <= capacity {
                return buffer[..count * KEY_PUBLIC_DER_LENGTH]
                    .chunks_exact(KEY_PUBLIC_DER_LENGTH)
                    .map(KeyPublic::from_der)
                    .collect();
            }

            capacity = count;
        }
    }

    /// Votes to (re-)admit a creator into the active voting set.
    ///
    /// A node that was kicked is no longer an active creator; restarting it
    /// with `joining_running_session` lets it sync but does not make it a voter
    /// again. Re-admission requires a supermajority of the current voters to
    /// call this for the creator being recovered.
    ///
    /// The address, public key, and capabilities must describe the creator
    /// exactly as in [`Peers::insert`]. The vote stays active for `timeout`
    /// waiting for the supermajority to gather.
    pub fn vote_add_node(
        &self,
        address: &str,
        public: &KeyPublic,
        capabilities: PeerCapabilities,
        timeout: Duration,
    ) -> crate::Result<()> {
        let address = CString::new(address).map_err(|_| crate::Error::Argument)?;

        let res = unsafe {
            tv_engine_vote_add_node(
                self.handle.as_ptr(),
                address.as_ptr(),
                public,
                capabilities.to_flags() as u8,
                timeout.as_secs(),
            )
        };

        res.ok()
    }

    /// Gracefully stops the engine.
    ///
    /// Once the engine has wound down, in-flight and subsequent calls to
    /// [`Engine::recv_message`] return `None`, so a consumer blocked on receive
    /// observes the stop even when no further consensus messages are flowing
    /// (e.g. the session has lost quorum). Non-blocking and idempotent; safe to
    /// call from the thread driving the engine.
    pub fn stop(&self) -> crate::Result<()> {
        unsafe { tv_engine_stop(self.handle.as_ptr()) }.ok()
    }
}

pub(crate) type TVEngine = c_void;

unsafe extern "C" {
    fn tv_engine_start(
        context: *mut TVContext,
        socket: *mut *mut TVSocket,
        options: *mut *mut TVOptions,
        secret: *const KeySecret,
        peers: *mut *mut TVPeers,
        engine: *mut Pointer<TVEngine>,
        joining_running_session: bool,
    ) -> TVResult;

    fn tv_engine_get_active_creators(
        engine: *const TVEngine,
        out_buf: *mut u8,
        cap_count: usize,
        out_count: *mut usize,
    ) -> TVResult;

    fn tv_engine_vote_add_node(
        engine: *const TVEngine,
        address: *const c_char,
        public: &KeyPublic,
        capabilities: u8,
        timeout_secs: u64,
    ) -> TVResult;

    fn tv_engine_stop(engine: *const TVEngine) -> TVResult;

    fn tv_engine_get_stall_state(
        engine: *const TVEngine,
        stalled: *mut bool,
        reachable: *mut u32,
        needed: *mut u32,
    ) -> TVResult;

    fn tv_engine_get_expired_transactions(engine: *const TVEngine, count: *mut u64) -> TVResult;
}

/// Application state sharing (engine `tv_engine_report_state` / `tv_engine_request_state`).
///
/// Both need [`Options::set_enable_state_sharing`](crate::Options::set_enable_state_sharing)
/// set to `true` before the engine starts.
impl Engine {
    /// Report this node's application state for the epoch a sync point began
    /// ([`SyncPoint::epoch_index`](crate::SyncPoint::epoch_index)).
    ///
    /// The engine signs the hash of `state` as this node's proof for the epoch; once a
    /// supermajority of active creators reported the same hash, a node that missed epochs can
    /// fetch that state with [`Engine::request_state`]. `state` must be derived deterministically
    /// from the finalized order, so that honest nodes report identical bytes.
    ///
    /// With [`Options::set_wait_for_state_report`](crate::Options::set_wait_for_state_report) the
    /// engine waits for this call at every epoch boundary; without it the engine also signs an
    /// empty state for the epoch.
    pub fn report_state(&self, epoch_index: u64, state: &[u8]) -> crate::Result<()> {
        unsafe {
            tv_engine_report_state(
                self.handle.as_ptr(),
                epoch_index,
                state.as_ptr(),
                state.len(),
            )
        }
        .ok()
    }

    /// Request the application state agreed for `epoch_index`.
    ///
    /// The result arrives exactly once on the returned channel, after the engine checked the
    /// downloaded state against the hash a supermajority signed. Poll it with `try_recv` next to
    /// `recv_message` (which must never be cancelled).
    pub fn request_state(
        &self,
        epoch_index: u64,
    ) -> crate::Result<std::sync::mpsc::Receiver<StateResult>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let user_data = Box::into_raw(Box::new(tx)) as *const c_void;
        let res = unsafe {
            tv_engine_request_state(self.handle.as_ptr(), epoch_index, state_callback, user_data)
        };
        if let Err(e) = res.ok() {
            // The callback will never run: reclaim the sender.
            drop(unsafe { Box::from_raw(user_data as *mut std::sync::mpsc::Sender<StateResult>) });
            return Err(e);
        }
        Ok(rx)
    }
}

/// Outcome of [`Engine::request_state`].
#[derive(Debug)]
pub enum StateResult {
    /// The agreed state, checked against the supermajority-signed hash.
    Ready(Vec<u8>),
    /// This node's own report for the epoch already matches the agreed state; nothing was
    /// downloaded.
    Converged,
    /// No state for the epoch was agreed and downloaded in time.
    TimedOut,
    /// The request was cancelled, for instance because the engine shut down.
    Cancelled,
    /// The request failed, for instance because state sharing is not enabled. Carries the
    /// engine's error when it reported one.
    Failed(Option<crate::Error>),
}

const TV_STATE_READY: u8 = 0;
const TV_STATE_CONVERGED: u8 = 1;
const TV_STATE_TIMED_OUT: u8 = 2;
const TV_STATE_CANCELLED: u8 = 3;
const TV_STATE_ERROR: u8 = 4;

extern "C" fn state_callback(
    res: TVResult,
    status: u8,
    data: *const u8,
    len: usize,
    user_data: *const c_void,
) {
    let tx = unsafe { Box::from_raw(user_data as *mut std::sync::mpsc::Sender<StateResult>) };
    let result = match status {
        TV_STATE_READY if len == 0 => StateResult::Ready(Vec::new()),
        TV_STATE_READY if !data.is_null() => {
            StateResult::Ready(unsafe { std::slice::from_raw_parts(data, len) }.to_vec())
        }
        TV_STATE_CONVERGED => StateResult::Converged,
        TV_STATE_TIMED_OUT => StateResult::TimedOut,
        TV_STATE_CANCELLED => StateResult::Cancelled,
        TV_STATE_ERROR => StateResult::Failed(res.ok().err()),
        _ => StateResult::Failed(res.ok().err()),
    };
    let _ = tx.send(result);
}

unsafe extern "C" {
    fn tv_engine_report_state(
        engine: *const TVEngine,
        epoch_index: u64,
        data: *const u8,
        len: usize,
    ) -> TVResult;

    fn tv_engine_request_state(
        engine: *const TVEngine,
        epoch_index: u64,
        callback: extern "C" fn(TVResult, u8, *const u8, usize, *const c_void),
        user_data: *const c_void,
    ) -> TVResult;
}
