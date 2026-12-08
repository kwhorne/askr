//! Who is in a presence channel — Pusher's `presence-` channels, across every worker.
//!
//! A presence subscription carries signed `channel_data`, `{"user_id": …, "user_info":
//! {…}}`. The subscriber gets everyone already there in its `subscription_succeeded`; the
//! others get `pusher_internal:member_added` when a user's first connection joins and
//! `member_removed` when their last one leaves. A user with three tabs open is one member.
//!
//! Connections are spread over the worker processes, so the members live in a table in
//! shared memory, mapped by the master before it forks and guarded by a short lock that
//! every process shares. The member events travel the broadcast ring like any other
//! event (see `pusher.rs`). A worker that dies without saying goodbye — SIGKILL, a crash —
//! leaves entries behind; the master's [`sweep`] removes them, and its members are
//! announced as gone.
//!
//! Limits, Pusher's where it has one: `user_id` 128 bytes, `user_info` 1 KB, 100 members
//! per channel; channel names 200 bytes, as for every event the ring carries. One user may
//! hold [`MAX_PER_USER`] subscriptions in an app, so that one signed-in user opening
//! sockets cannot fill the table for everyone. Members are known per Askr instance: with
//! the SQL broadcast backend spanning several machines, each lists only the members
//! connected to it, and announces only those — a member event carries the instance it
//! came from, and the others pass it by.

use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

pub const MAX_USER_ID: usize = 128;
pub const MAX_USER_INFO: usize = 1024;
/// Users per channel, as Pusher allows.
pub const MAX_MEMBERS: usize = 100;
const CHAN_MAX: usize = crate::broadcast::CHAN_MAX;
/// Presence subscriptions one instance holds, every channel and app together.
const SLOTS: usize = 4096;
/// Presence subscriptions one user holds in one app, every channel and connection
/// together: many tabs, each in a few channels.
pub const MAX_PER_USER: usize = 64;

#[repr(C)]
struct Slot {
    /// The process holding the connection; 0: free.
    pid: i32,
    chan_len: u16,
    id_len: u16,
    info_len: u16,
    /// The connection's number within its process.
    sock: u64,
    /// [`app_tag`] of its `[[pusher.app]]`; 0 without apps.
    app: u64,
    chan: [u8; CHAN_MAX],
    /// `user_id`, as a string.
    id: [u8; MAX_USER_ID],
    /// `user_info` as JSON; empty for none.
    info: [u8; MAX_USER_INFO],
}

#[repr(C)]
struct Table {
    /// The pid holding the lock; 0: free. See `shmlock`.
    lock: AtomicU32,
    /// Counts every change, under the lock. A member event carries the number of its
    /// change, and a subscriber skips those its snapshot already holds — else a user who
    /// was there all along could be announced as joining, from an event still on its way.
    version: u64,
    /// This instance, for the member events it announces: random, set by the master.
    node: u64,
    slots: [Slot; SLOTS],
}

static TABLE: AtomicPtr<Table> = AtomicPtr::new(ptr::null_mut());

/// Map the table. Call in the master before forking, with the Pusher endpoints on.
pub fn init() {
    if !TABLE.load(Ordering::SeqCst).is_null() {
        return;
    }
    let size = std::mem::size_of::<Table>();
    // SAFETY: anonymous shared mapping; zeroed pages are an empty table and a free lock.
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
        tracing::warn!("presence: mmap failed; presence channels will list no members");
        return;
    }
    let mut raw = [0u8; 8];
    let random = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut raw))
        .is_ok();
    let node = if random {
        u64::from_ne_bytes(raw)
    } else {
        // Different enough between machines for what it is used for.
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        t ^ u64::from(std::process::id()).rotate_left(32)
    };
    // SAFETY: just mapped; nothing else has it yet.
    unsafe { (*(p as *mut Table)).node = node.max(1) };
    TABLE.store(p as *mut Table, Ordering::SeqCst);
}

/// This instance's id, which its member events carry; 0 without a table.
pub fn node() -> u64 {
    // SAFETY: mapped for the life of the process; written once before the first fork.
    table().map_or(0, |t| unsafe { (*t).node })
}

fn table() -> Option<*mut Table> {
    let p = TABLE.load(Ordering::SeqCst);
    (!p.is_null()).then_some(p)
}

/// A `[[pusher.app]]` id as the table keeps it: FNV-1a, never 0 (which means no app).
/// The ids are the operator's own, from the config, so a collision is not something a
/// client can arrange.
pub fn app_tag(app: Option<&str>) -> u64 {
    let Some(app) = app else { return 0 };
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in app.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h.max(1)
}

/// One connection, as the table knows it: its process and its number there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sock {
    pub pid: i32,
    pub seq: u64,
}

/// A member, as the protocol sends it: `user_id` as a string, `user_info` as JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: String,
    pub info: Option<String>,
}

impl Member {
    /// `{"user_id":…,"user_info":…}`: the data of `member_added`.
    pub fn added_data(&self) -> String {
        format!(
            r#"{{"user_id":{},"user_info":{}}}"#,
            serde_json::Value::String(self.id.clone()),
            self.info.as_deref().unwrap_or("null")
        )
    }
}

/// Why a presence subscription was refused.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The channel already has [`MAX_MEMBERS`] users.
    ChannelFull,
    /// Every slot of the table is taken.
    TableFull,
    /// The user holds [`MAX_PER_USER`] subscriptions in the app already.
    UserLimit,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::ChannelFull => write!(f, "presence channel is full ({MAX_MEMBERS} members)"),
            Refused::TableFull => f.write_str("too many presence subscriptions on this server"),
            Refused::UserLimit => write!(
                f,
                "this user is in too many presence channels at once ({MAX_PER_USER})"
            ),
        }
    }
}

/// What a subscriber learns on joining.
#[derive(Debug, PartialEq, Eq)]
pub struct Joined {
    /// `{"presence":{"count","ids","hash"}}`, the data of `subscription_succeeded`.
    pub presence: String,
    /// Whether this is the user's first connection to the channel: then the others are
    /// told `member_added`.
    pub first: bool,
    /// The table's version as of the snapshot, this join included.
    pub version: u64,
}

/// Add `sock` to `channel` as `member`. A connection that is already there is not added
/// twice.
pub fn join(app: u64, channel: &str, sock: Sock, member: &Member) -> Result<Joined, Refused> {
    let Some(t) = table() else {
        return Ok(Joined {
            presence: presence_data(&[]),
            first: false,
            version: 0,
        });
    };
    let _held = Lock::take(t);
    // SAFETY: the table is mapped for the life of the process, and the lock is held.
    unsafe { join_in(t, app, channel.as_bytes(), sock, member) }
}

/// Remove `sock` from `channel`. Returns the user who left, when that was their last
/// connection to it — the others are then told `member_removed` — and the version of
/// that change.
pub fn leave(app: u64, channel: &str, sock: Sock) -> Option<(String, u64)> {
    let t = table()?;
    let _held = Lock::take(t);
    // SAFETY: as in `join`.
    let (gone, version) = unsafe {
        remove_where(t, |s| {
            s.sock == sock.seq
                && s.pid == sock.pid
                && s.app == app
                && &s.chan[..s.chan_len as usize] == channel.as_bytes()
        })
    };
    gone.into_iter().next().map(|(_, _, id)| (id, version))
}

/// A departed member: its app tag, channel and `user_id`.
pub type Departed = (u64, String, String);

/// Remove every channel `sock` was in — its connection closed. Returns the users that
/// left a channel for good, and the version of that change.
pub fn leave_all(sock: Sock) -> (Vec<Departed>, u64) {
    let Some(t) = table() else {
        return (Vec::new(), 0);
    };
    let _held = Lock::take(t);
    // SAFETY: as in `join`.
    unsafe { remove_where(t, |s| s.pid == sock.pid && s.sock == sock.seq) }
}

/// Remove the entries of processes that are gone. The master calls it now and then: a
/// worker killed or crashed never ran its connections' goodbyes.
pub fn sweep() -> (Vec<Departed>, u64) {
    let Some(t) = table() else {
        return (Vec::new(), 0);
    };
    let _held = Lock::take(t);
    let mut dead: Vec<i32> = Vec::new();
    // SAFETY: as in `join`.
    unsafe {
        remove_where(t, |s| {
            if dead.contains(&s.pid) {
                return true;
            }
            if gone(s.pid) {
                dead.push(s.pid);
                return true;
            }
            false
        })
    }
}

/// No process `pid` any more. A zombie still counts as there: until it is reaped, its
/// pid can't be reused.
fn gone(pid: i32) -> bool {
    let r = unsafe { libc::kill(pid, 0) };
    r == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// The process-shared lock, as the cache and the queue hold theirs (`shmlock`): taken
/// over from a holder that died, and from one stuck far longer than any scan of this
/// table takes. Held for a scan, never across an await or I/O.
struct Lock(*mut Table);

impl Lock {
    fn take(t: *mut Table) -> Lock {
        // SAFETY: `t` is mapped; the lock word is an atomic.
        crate::shmlock::acquire(unsafe { &(*t).lock });
        Lock(t)
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: as in `take`.
        crate::shmlock::release(unsafe { &(*self.0).lock });
    }
}

/// # Safety
/// `t` is mapped and its lock held.
unsafe fn join_in(
    t: *mut Table,
    app: u64,
    channel: &[u8],
    sock: Sock,
    member: &Member,
) -> Result<Joined, Refused> {
    let slots = &mut (*t).slots;
    let here = |s: &Slot| s.pid != 0 && s.app == app && &s.chan[..s.chan_len as usize] == channel;
    let mut members: Vec<Member> = Vec::new();
    let mut already = false;
    let mut free = None;
    let mut held = 0;
    for (i, s) in slots.iter().enumerate() {
        if s.pid == 0 {
            free.get_or_insert(i);
            continue;
        }
        if s.app == app && &s.id[..s.id_len as usize] == member.id.as_bytes() {
            held += 1;
        }
        if !here(s) {
            continue;
        }
        if s.pid == sock.pid && s.sock == sock.seq {
            already = true;
        }
        let id = String::from_utf8_lossy(&s.id[..s.id_len as usize]).into_owned();
        if !members.iter().any(|m| m.id == id) {
            let info = (s.info_len > 0)
                .then(|| String::from_utf8_lossy(&s.info[..s.info_len as usize]).into_owned());
            members.push(Member { id, info });
        }
    }
    let first = !members.iter().any(|m| m.id == member.id);
    if !already {
        if first && members.len() >= MAX_MEMBERS {
            return Err(Refused::ChannelFull);
        }
        if held >= MAX_PER_USER {
            return Err(Refused::UserLimit);
        }
        let i = free.ok_or(Refused::TableFull)?;
        let s = &mut slots[i];
        let (id, info) = (
            member.id.as_bytes(),
            member.info.as_deref().unwrap_or("").as_bytes(),
        );
        s.chan[..channel.len()].copy_from_slice(channel);
        s.chan_len = channel.len() as u16;
        s.id[..id.len()].copy_from_slice(id);
        s.id_len = id.len() as u16;
        s.info[..info.len()].copy_from_slice(info);
        s.info_len = info.len() as u16;
        s.app = app;
        s.sock = sock.seq;
        s.pid = sock.pid;
        if first {
            members.push(member.clone());
        }
        (*t).version += 1;
    }
    Ok(Joined {
        presence: presence_data(&members),
        first: first && !already,
        version: (*t).version,
    })
}

/// Free the slots `which` picks. Returns, for each user who left a channel with that,
/// their app tag, the channel and their `user_id`; and the version of the change.
///
/// # Safety
/// `t` is mapped and its lock held.
unsafe fn remove_where(
    t: *mut Table,
    mut which: impl FnMut(&Slot) -> bool,
) -> (Vec<Departed>, u64) {
    let mut removed = false;
    let slots = &mut (*t).slots;
    let mut left: Vec<(u64, Vec<u8>, Vec<u8>)> = Vec::new();
    for s in slots.iter_mut() {
        if s.pid != 0 && which(s) {
            s.pid = 0;
            removed = true;
            let key = (
                s.app,
                s.chan[..s.chan_len as usize].to_vec(),
                s.id[..s.id_len as usize].to_vec(),
            );
            if !left.contains(&key) {
                left.push(key);
            }
        }
    }
    // Gone for good only if no other connection of theirs is still in the channel.
    left.retain(|(app, chan, id)| {
        !slots.iter().any(|s| {
            s.pid != 0
                && s.app == *app
                && &s.chan[..s.chan_len as usize] == chan.as_slice()
                && &s.id[..s.id_len as usize] == id.as_slice()
        })
    });
    if removed {
        (*t).version += 1;
    }
    let left = left
        .into_iter()
        .map(|(app, chan, id)| {
            (
                app,
                String::from_utf8_lossy(&chan).into_owned(),
                String::from_utf8_lossy(&id).into_owned(),
            )
        })
        .collect();
    (left, (*t).version)
}

/// `{"presence":{"count":…,"ids":[…],"hash":{id: user_info}}}`.
fn presence_data(members: &[Member]) -> String {
    let mut ids = Vec::with_capacity(members.len());
    let mut hash = String::from("{");
    for (i, m) in members.iter().enumerate() {
        let id = serde_json::Value::String(m.id.clone()).to_string();
        if i > 0 {
            hash.push(',');
        }
        hash.push_str(&id);
        hash.push(':');
        hash.push_str(m.info.as_deref().unwrap_or("null"));
        ids.push(id);
    }
    hash.push('}');
    format!(
        r#"{{"presence":{{"count":{},"ids":[{}],"hash":{hash}}}}}"#,
        members.len(),
        ids.join(",")
    )
}

/// The member a presence subscription's `channel_data` describes, or why it is not one.
/// `user_id` may be a string or a number — Laravel sends the model's key as it is — and
/// is kept as a string, as Pusher does.
pub fn member_from(channel_data: Option<&str>) -> Result<Member, String> {
    let v: serde_json::Value = channel_data
        .and_then(|d| serde_json::from_str(d).ok())
        .ok_or("a presence channel needs channel_data with a user_id")?;
    let id = match v.get("user_id") {
        Some(serde_json::Value::String(s)) if !s.is_empty() => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => return Err("channel_data has no user_id".into()),
    };
    if id.len() > MAX_USER_ID {
        return Err(format!("user_id is longer than {MAX_USER_ID} bytes"));
    }
    let info = match v.get("user_info") {
        None | Some(serde_json::Value::Null) => None,
        Some(i) => Some(i.to_string()),
    };
    if info.as_ref().is_some_and(|i| i.len() > MAX_USER_INFO) {
        return Err(format!("user_info is larger than {MAX_USER_INFO} bytes"));
    }
    Ok(Member { id, info })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A table of its own, so the tests don't share members with each other.
    fn local() -> *mut Table {
        let layout = std::alloc::Layout::new::<Table>();
        // SAFETY: all-zero is an empty table; leaked for the test's life.
        unsafe { std::alloc::alloc_zeroed(layout) as *mut Table }
    }

    fn m(id: &str, name: &str) -> Member {
        Member {
            id: id.into(),
            info: Some(format!(r#"{{"name":"{name}"}}"#)),
        }
    }

    fn sock(pid: i32, seq: u64) -> Sock {
        Sock { pid, seq }
    }

    fn join_at(t: *mut Table, app: u64, ch: &str, s: Sock, who: &Member) -> Joined {
        unsafe { join_in(t, app, ch.as_bytes(), s, who) }.unwrap()
    }

    fn leave_at(t: *mut Table, app: u64, ch: &str, s: Sock) -> Vec<Departed> {
        let (gone, _) = unsafe {
            remove_where(t, |x| {
                x.pid == s.pid
                    && x.sock == s.seq
                    && x.app == app
                    && &x.chan[..x.chan_len as usize] == ch.as_bytes()
            })
        };
        gone
    }

    #[test]
    fn a_subscriber_sees_who_is_there_and_a_user_is_one_member_however_many_tabs() {
        let t = local();
        let a = join_at(t, 0, "presence-room", sock(10, 1), &m("1", "Ada"));
        assert!(a.first);
        assert_eq!(a.version, 1);
        assert_eq!(
            a.presence,
            r#"{"presence":{"count":1,"ids":["1"],"hash":{"1":{"name":"Ada"}}}}"#
        );
        // Ada again, in another tab in another worker: not a new member.
        let a2 = join_at(t, 0, "presence-room", sock(11, 7), &m("1", "Ada"));
        assert!(!a2.first);
        let b = join_at(t, 0, "presence-room", sock(10, 2), &m("2", "Bo"));
        assert!(b.first);
        assert_eq!(
            b.presence,
            r#"{"presence":{"count":2,"ids":["1","2"],"hash":{"1":{"name":"Ada"},"2":{"name":"Bo"}}}}"#
        );
        // A repeated subscribe on the same socket changes nothing.
        let again = join_at(t, 0, "presence-room", sock(10, 2), &m("2", "Bo"));
        assert!(!again.first);
        assert_eq!(again.presence, b.presence);
        assert_eq!(again.version, b.version, "and is no change");

        // Ada closes one tab: still there. Closes the other: gone.
        assert!(leave_at(t, 0, "presence-room", sock(10, 1)).is_empty());
        assert_eq!(
            leave_at(t, 0, "presence-room", sock(11, 7)),
            [(0, "presence-room".to_string(), "1".to_string())]
        );
    }

    /// One signed-in user opening sockets fills their own share, not the table: the
    /// subscription past it is refused, and everyone else still gets in.
    #[test]
    fn one_user_cannot_fill_the_table() {
        let t = local();
        let shop = app_tag(Some("shop"));
        for i in 0..MAX_PER_USER {
            let ch = format!("presence-room-{}", i % 8);
            join_at(t, shop, &ch, sock(10, i as u64 + 1), &m("1", "Ada"));
        }
        let over = unsafe { join_in(t, shop, b"presence-room-0", sock(10, 999), &m("1", "Ada")) };
        assert_eq!(over, Err(Refused::UserLimit));
        // Another user, and the same user id in another app, are not held back.
        join_at(t, shop, "presence-room-0", sock(11, 1), &m("2", "Bo"));
        join_at(
            t,
            app_tag(Some("blog")),
            "presence-room-0",
            sock(11, 2),
            &m("1", "Ada"),
        );
        // A tab that closes makes room again.
        leave_at(t, shop, "presence-room-0", sock(10, 1));
        join_at(t, shop, "presence-room-0", sock(10, 999), &m("1", "Ada"));
    }

    #[test]
    fn apps_and_channels_keep_their_members_apart() {
        let t = local();
        let (shop, blog) = (app_tag(Some("shop")), app_tag(Some("blog")));
        assert_ne!(shop, blog);
        assert_ne!(shop, 0);
        join_at(t, shop, "presence-room", sock(10, 1), &m("1", "Ada"));
        let other_app = join_at(t, blog, "presence-room", sock(10, 2), &m("2", "Bo"));
        assert!(
            other_app.presence.contains(r#""count":1"#),
            "{}",
            other_app.presence
        );
        let other_chan = join_at(t, shop, "presence-lobby", sock(10, 3), &m("3", "Cy"));
        assert!(
            other_chan.presence.contains(r#""ids":["3"]"#),
            "{}",
            other_chan.presence
        );
    }

    #[test]
    fn a_dead_workers_members_are_swept_and_announced_once() {
        let t = local();
        join_at(t, 0, "presence-a", sock(10, 1), &m("1", "Ada"));
        join_at(t, 0, "presence-b", sock(10, 1), &m("1", "Ada"));
        join_at(t, 0, "presence-a", sock(10, 2), &m("2", "Bo"));
        join_at(t, 0, "presence-a", sock(20, 1), &m("2", "Bo"));
        // Worker 10 dies: Ada leaves both channels; Bo still has a tab in worker 20.
        let (mut gone, _) = unsafe { remove_where(t, |s| s.pid == 10) };
        gone.sort();
        assert_eq!(
            gone,
            [
                (0, "presence-a".to_string(), "1".to_string()),
                (0, "presence-b".to_string(), "1".to_string()),
            ]
        );
        let now = join_at(t, 0, "presence-a", sock(30, 1), &m("3", "Cy"));
        assert!(
            now.presence.contains(r#""ids":["2","3"]"#),
            "{}",
            now.presence
        );
    }

    #[test]
    fn a_full_channel_refuses_a_new_user_but_not_another_tab() {
        let t = local();
        for i in 0..MAX_MEMBERS {
            join_at(
                t,
                0,
                "presence-full",
                sock(10, i as u64),
                &m(&i.to_string(), "x"),
            );
        }
        let new = unsafe { join_in(t, 0, b"presence-full", sock(11, 1), &m("new", "x")) };
        assert_eq!(new, Err(Refused::ChannelFull));
        let tab = unsafe { join_in(t, 0, b"presence-full", sock(11, 2), &m("0", "x")) };
        assert!(tab.is_ok_and(|j| !j.first));
    }

    #[test]
    fn channel_data_becomes_a_member_within_pushers_limits() {
        assert_eq!(
            member_from(Some(r#"{"user_id":42,"user_info":{"name":"Ada"}}"#)),
            Ok(Member {
                id: "42".into(),
                info: Some(r#"{"name":"Ada"}"#.into())
            })
        );
        assert_eq!(
            member_from(Some(r#"{"user_id":"u-1"}"#)),
            Ok(Member {
                id: "u-1".into(),
                info: None
            })
        );
        assert!(member_from(None).is_err());
        assert!(member_from(Some("not json")).is_err());
        assert!(member_from(Some(r#"{"user_info":{}}"#)).is_err());
        assert!(member_from(Some(r#"{"user_id":""}"#)).is_err());
        let long = format!(r#"{{"user_id":"{}"}}"#, "x".repeat(MAX_USER_ID + 1));
        assert!(member_from(Some(&long)).is_err());
        let big = format!(
            r#"{{"user_id":1,"user_info":{{"bio":"{}"}}}}"#,
            "x".repeat(MAX_USER_INFO)
        );
        assert!(member_from(Some(&big)).is_err());
        let m = member_from(Some(r#"{"user_id":"a\"b","user_info":{"n":1}}"#)).unwrap();
        assert_eq!(m.added_data(), r#"{"user_id":"a\"b","user_info":{"n":1}}"#);
    }

    #[test]
    fn the_lock_is_taken_over_from_a_holder_that_died() {
        let t = local();
        // A pid that is not running: far above any pid_max.
        unsafe { (*t).lock.store(i32::MAX as u32 - 1, Ordering::SeqCst) };
        let held = Lock::take(t);
        assert_eq!(
            unsafe { (*t).lock.load(Ordering::SeqCst) },
            std::process::id()
        );
        drop(held);
        assert_eq!(unsafe { (*t).lock.load(Ordering::SeqCst) }, 0);
    }
}
