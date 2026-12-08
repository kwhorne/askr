//! Shared-memory broadcast ring — the fan-out bus behind `askr_broadcast()`.
//!
//! PHP (in any worker or sidecar) publishes an event into a circular buffer in
//! shared memory. Every worker process has a background task tailing the ring
//! and pushing matching events to the SSE connections it holds locally. So a
//! publish from *any* process reaches subscribers in *all* processes — with no
//! external broker (this is the in-binary alternative to Reverb/Pusher for the
//! common case).
//!
//! A light seqlock per slot keeps reads consistent under concurrent writes; a
//! slow reader that falls more than a ring behind simply drops the oldest
//! events (fine for live updates).
//!
//! Each slot is 16 KiB and starts on a page: room for a Pusher event's 10 KB of `data`,
//! JSON-escaped, with its name and bookkeeping. Memory is taken a page at a time as it
//! is written, so a ring of small events costs about a page per slot — 4 MB — and only
//! large events use the rest.

use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

/// Channel names, on publish and on subscribe. Askr's own limit: long enough for
/// Laravel's model channels (`private-App.Models.Team.Member.{uuid}`).
pub(crate) const CHAN_MAX: usize = 200;
/// The event as stored: the rest of a 16 KiB slot.
pub(crate) const PAYLOAD_MAX: usize = SLOT_SIZE - 16 - CHAN_MAX;
const SLOT_SIZE: usize = 16 * 1024;
const RING_SLOTS: u64 = 1024;

#[repr(C)]
struct Event {
    seq: AtomicU64, // commit marker; 0 = empty
    chan_len: u32,
    payload_len: u32,
    chan: [u8; CHAN_MAX],
    payload: [u8; PAYLOAD_MAX],
}

#[repr(C)]
struct Ring {
    write_seq: AtomicU64,
    /// To the end of the first page, so that every slot starts on one.
    _pad: [u64; 511],
    slots: [Event; RING_SLOTS as usize],
}

const _: () = assert!(std::mem::size_of::<Event>() == SLOT_SIZE);
const _: () = assert!(std::mem::offset_of!(Ring, slots) == 4096);

static RING_PTR: AtomicPtr<Ring> = AtomicPtr::new(ptr::null_mut());

/// A delivered event: (channel, payload).
pub type Delivered = (Vec<u8>, Vec<u8>);

/// Map the shared ring. Call in the master before forking.
pub fn init() {
    if !RING_PTR.load(Ordering::SeqCst).is_null() {
        return;
    }
    let size = std::mem::size_of::<Ring>();
    // SAFETY: anonymous shared mapping; zeroed pages are a valid empty ring.
    let p = unsafe {
        libc::mmap(
            ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        tracing::warn!("broadcast: mmap failed; disabled");
        return;
    }
    RING_PTR.store(p as *mut Ring, Ordering::SeqCst);
    tracing::info!(mib = size / 1024 / 1024, "broadcast ring mapped");
}

pub fn enabled() -> bool {
    // The L2 (durable, replicated) pub/sub backend counts as enabled even when
    // the L1 shared-memory ring is not mapped (elyra-13).
    #[cfg(feature = "sql-backend")]
    if crate::broadcast_sql::enabled() {
        return true;
    }
    !RING_PTR.load(Ordering::SeqCst).is_null()
}

fn ring() -> Option<*mut Ring> {
    let p = RING_PTR.load(Ordering::SeqCst);
    if p.is_null() {
        None
    } else {
        Some(p)
    }
}

/// Publish an event. Returns false if disabled or the event is too large.
pub fn publish(chan: &[u8], payload: &[u8]) -> bool {
    #[cfg(feature = "sql-backend")]
    if crate::broadcast_sql::enabled() {
        return crate::broadcast_sql::publish(chan, payload);
    }
    let Some(r) = ring() else {
        return false;
    };
    if chan.len() > CHAN_MAX || payload.len() > PAYLOAD_MAX {
        return false;
    }
    // SAFETY: shared mapping; distinct seq → distinct slot for concurrent
    // publishers (collisions only N apart, caught by the reader's seqlock).
    unsafe { write_slot(r, chan, payload) };
    true
}

/// Reserve the next sequence number and write the event into its slot — the seqlock's
/// writer side, as `cache.rs` does it.
///
/// # Safety
/// `r` points at a mapped ring; `chan` and `payload` fit their fields.
unsafe fn write_slot(r: *mut Ring, chan: &[u8], payload: &[u8]) {
    let seq = (*r).write_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let slot = &raw mut (*r).slots[((seq - 1) % RING_SLOTS) as usize];
    // Mark in-progress (seq 0) so a reader can't accept a half-written slot. The fence
    // keeps the writes below from becoming visible before the marker: a Release store
    // orders what came *before* it, not after, and on ARM64 a reader could otherwise see
    // the new bytes under the old sequence number and accept a torn event.
    (*slot).seq.store(0, Ordering::SeqCst);
    std::sync::atomic::fence(Ordering::SeqCst);
    {
        ptr::write(ptr::addr_of_mut!((*slot).chan_len), chan.len() as u32);
        ptr::write(ptr::addr_of_mut!((*slot).payload_len), payload.len() as u32);
        ptr::copy_nonoverlapping(
            chan.as_ptr(),
            ptr::addr_of_mut!((*slot).chan) as *mut u8,
            chan.len(),
        );
        ptr::copy_nonoverlapping(
            payload.as_ptr(),
            ptr::addr_of_mut!((*slot).payload) as *mut u8,
            payload.len(),
        );
        (*slot).seq.store(seq, Ordering::Release); // commit
    }
}

/// The current write sequence — a subscriber starts here to skip history.
pub fn current_seq() -> u64 {
    #[cfg(feature = "sql-backend")]
    if crate::broadcast_sql::enabled() {
        return crate::broadcast_sql::current_seq();
    }
    ring()
        .map(|r| unsafe { (*r).write_seq.load(Ordering::Acquire) })
        .unwrap_or(0)
}

/// Read events with sequence in `(last, now]`. Returns the events and the new
/// `last`. Events older than a full ring are dropped.
///
/// `last` only moves past events that were delivered or are gone for good. A publisher
/// takes its sequence number before it writes, so a later one can commit first; skipping
/// the slot still being written, as this once did, lost that event for every subscriber
/// — the next read started after it. Now the read stops there and picks it up on the
/// next pass. A slot that stays unwritten for [`STALL_LIMIT`] (its publisher died
/// between the two steps) is given up on, so one dead process cannot stall the ring.
pub fn read_from(last: u64) -> (Vec<Delivered>, u64) {
    #[cfg(feature = "sql-backend")]
    if crate::broadcast_sql::enabled() {
        return crate::broadcast_sql::read_from(last);
    }
    let Some(r) = ring() else {
        return (Vec::new(), last);
    };
    let mut stall = STALL.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the ring is mapped for the life of the process.
    unsafe { read_ring(r, last, &mut stall, std::time::Instant::now()) }
}

/// How long a reserved but unwritten slot holds up the readers.
const STALL_LIMIT: std::time::Duration = std::time::Duration::from_secs(1);

/// The slot this process's reader is waiting on, and since when.
static STALL: std::sync::Mutex<Option<(u64, std::time::Instant)>> = std::sync::Mutex::new(None);

/// The seqlock's reader side, on any ring.
///
/// # Safety
/// `r` points at a mapped ring.
unsafe fn read_ring(
    r: *const Ring,
    last: u64,
    stall: &mut Option<(u64, std::time::Instant)>,
    now: std::time::Instant,
) -> (Vec<Delivered>, u64) {
    let w = (*r).write_seq.load(Ordering::Acquire);
    if w == 0 || w <= last {
        return (Vec::new(), last.max(w));
    }
    let start = (last + 1).max(w.saturating_sub(RING_SLOTS - 1));
    let mut out = Vec::new();
    let mut done = start - 1;
    for s in start..=w {
        let slot = &raw const (*r).slots[((s - 1) % RING_SLOTS) as usize];
        let v1 = (*slot).seq.load(Ordering::Acquire);
        if v1 > s {
            // Overwritten by a later lap: this reader fell a whole ring behind.
            done = s;
            continue;
        }
        if v1 != s {
            // Reserved, not yet committed (0, or the previous lap's number).
            match *stall {
                Some((seq, since)) if seq == s && now.duration_since(since) >= STALL_LIMIT => {
                    tracing::warn!(
                        seq = s,
                        "broadcast: an event was reserved and never \
                        written (its publisher died?) — skipping it"
                    );
                    *stall = None;
                    done = s;
                    continue;
                }
                Some((seq, _)) if seq == s => {}
                _ => *stall = Some((s, now)),
            }
            break;
        }
        // Volatile for the lengths and a copy for the bytes, then a fence before the
        // second look at the counter, so no read above can move past it — the same
        // reader `cache.rs` uses.
        let clen = (ptr::read_volatile(ptr::addr_of!((*slot).chan_len)) as usize).min(CHAN_MAX);
        let plen =
            (ptr::read_volatile(ptr::addr_of!((*slot).payload_len)) as usize).min(PAYLOAD_MAX);
        let mut chan = vec![0u8; clen];
        ptr::copy_nonoverlapping(
            ptr::addr_of!((*slot).chan) as *const u8,
            chan.as_mut_ptr(),
            clen,
        );
        let mut payload = vec![0u8; plen];
        ptr::copy_nonoverlapping(
            ptr::addr_of!((*slot).payload) as *const u8,
            payload.as_mut_ptr(),
            plen,
        );
        std::sync::atomic::fence(Ordering::Acquire);
        if (*slot).seq.load(Ordering::Relaxed) == s {
            out.push((chan, payload));
        }
        // Changed under us: only a later lap rewrites a committed slot.
        done = s;
    }
    if stall.is_some_and(|(seq, _)| seq <= done) {
        *stall = None;
    }
    (out, done)
}

// --- PHP bridge -----------------------------------------------------------

use std::ffi::{c_char, c_int};

extern "C" fn c_broadcast(
    chan: *const c_char,
    clen: usize,
    payload: *const c_char,
    plen: usize,
) -> c_int {
    crate::ffi::guard("broadcast::publish", 0, || {
        let chan = unsafe { crate::ffi::bytes(chan, clen) };
        let payload = unsafe { crate::ffi::bytes(payload, plen) };
        publish(chan, payload) as c_int
    })
}

/// Register the broadcast callback with the shim for this process.
pub fn register_bridge() {
    #[cfg(feature = "sql-backend")]
    if crate::broadcast_sql::enabled() {
        crate::broadcast_sql::register_bridge();
        return;
    }
    if !enabled() {
        return;
    }
    unsafe { askr_php::broadcast_bridge::askr_php_set_broadcast_bridge(c_broadcast) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_publish_read() {
        init();
        assert!(enabled());
        let start = current_seq();
        assert!(publish(b"orders", b"created:1"));
        assert!(publish(b"chat", b"hi"));
        let (events, _last) = read_from(start);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], (b"orders".to_vec(), b"created:1".to_vec()));
        assert_eq!(events[1], (b"chat".to_vec(), b"hi".to_vec()));
    }

    /// A ring of its own, so these tests don't share sequence numbers with others.
    fn local_ring() -> *mut Ring {
        let layout = std::alloc::Layout::new::<Ring>();
        // SAFETY: all-zero is an empty ring; leaked for the test's life.
        unsafe { std::alloc::alloc_zeroed(layout) as *mut Ring }
    }

    /// Take a sequence number without writing it: a publisher between its two steps.
    unsafe fn reserve(r: *mut Ring) -> u64 {
        (*r).write_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    unsafe fn commit(r: *mut Ring, seq: u64, chan: &[u8], payload: &[u8]) {
        let slot = &raw mut (*r).slots[((seq - 1) % RING_SLOTS) as usize];
        (*slot).chan_len = chan.len() as u32;
        (*slot).payload_len = payload.len() as u32;
        ptr::copy_nonoverlapping(
            chan.as_ptr(),
            ptr::addr_of_mut!((*slot).chan) as *mut u8,
            chan.len(),
        );
        ptr::copy_nonoverlapping(
            payload.as_ptr(),
            ptr::addr_of_mut!((*slot).payload) as *mut u8,
            payload.len(),
        );
        (*slot).seq.store(seq, Ordering::Release);
    }

    #[test]
    fn an_event_committed_out_of_order_is_still_delivered() {
        let r = local_ring();
        let mut stall = None;
        let t0 = std::time::Instant::now();
        unsafe {
            let a = reserve(r); // a publisher is preempted here...
            write_slot(r, b"c", b"second"); // ...while the next one finishes
            let (got, last) = read_ring(r, 0, &mut stall, t0);
            assert!(got.is_empty(), "nothing past the unwritten slot yet");
            assert_eq!(last, 0, "and the reader stays before it");

            commit(r, a, b"c", b"first");
            let (got, last) = read_ring(r, last, &mut stall, t0);
            let payloads: Vec<&[u8]> = got.iter().map(|(_, p)| p.as_slice()).collect();
            assert_eq!(payloads, [b"first".as_slice(), b"second".as_slice()]);
            assert_eq!(last, 2);
            assert!(stall.is_none());
        }
    }

    #[test]
    fn a_slot_its_publisher_never_wrote_stops_holding_up_the_ring() {
        let r = local_ring();
        let mut stall = None;
        let t0 = std::time::Instant::now();
        unsafe {
            reserve(r); // and then the publisher dies
            write_slot(r, b"c", b"after");
            assert!(read_ring(r, 0, &mut stall, t0).0.is_empty());
            let soon = t0 + STALL_LIMIT / 2;
            assert!(read_ring(r, 0, &mut stall, soon).0.is_empty());
            let (got, last) = read_ring(r, 0, &mut stall, t0 + STALL_LIMIT);
            assert_eq!(got, [(b"c".to_vec(), b"after".to_vec())]);
            assert_eq!(last, 2);
        }
    }

    #[test]
    fn a_reader_a_whole_ring_behind_moves_on() {
        let r = local_ring();
        let mut stall = None;
        let now = std::time::Instant::now();
        unsafe {
            for i in 0..RING_SLOTS + 5 {
                write_slot(r, b"c", i.to_string().as_bytes());
            }
            let (got, last) = read_ring(r, 0, &mut stall, now);
            assert_eq!(last, RING_SLOTS + 5);
            assert_eq!(
                got.len() as u64,
                RING_SLOTS,
                "the oldest are gone, the last ring arrives"
            );
            assert_eq!(
                got.last().unwrap().1,
                (RING_SLOTS + 4).to_string().into_bytes()
            );
        }
    }
}
