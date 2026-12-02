//! Command allocators and command lists.
//!
//! The title's inlined code writes packets into a list only while its put
//! pointer is below a limit, and calls the list's method otherwise. Our
//! lists keep the pointer and every limit at zero, so every command reaches
//! the table as a call.
//!
//! Windows lists record onto a host command list as their methods are called
//! (decision 0007); Linux retains Vulkan-supported operations until queue
//! submission. Draw state lives in `crate::draw` on Windows. Methods not
//! written yet log once with their caller, so a run lists what to do next.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::mem::offset_of;

use crate::object::{
    self, ALLOCATOR, E_INVALIDARG, HRESULT, Iid, LIST, Object, S_OK, Table, This, guid,
};
use crate::queue::Written;
use crate::resource::PAGEABLE_IIDS;

#[cfg(windows)]
pub(crate) mod thin;

const ALLOCATOR_IIDS: [Iid; 4] = [
    guid(
        0x6102dee4,
        0xaf59,
        0x4b09,
        [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The list interfaces up to `ID3D12GraphicsCommandList6` (the table has
/// all their slots): those whose ids are the same as on PC, the console's
/// own List5 and List6 (the title asks for List6), then the
/// device child's.
const LIST_IIDS: [Iid; 10] = [
    guid(
        0x7116d91c,
        0xe7e4,
        0x47ce,
        [0xb8, 0xc6, 0xec, 0x81, 0x68, 0xf4, 0x37, 0xe5],
    ),
    guid(
        0x5b160d0f,
        0xac1b,
        0x4185,
        [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
    ),
    guid(
        0x553103fb,
        0x1fe7,
        0x4557,
        [0xbb, 0x38, 0x94, 0x6d, 0x7d, 0x0e, 0x7c, 0xa7],
    ),
    guid(
        0x38c3e585,
        0xff17,
        0x412c,
        [0x91, 0x50, 0x4f, 0xc6, 0xf9, 0xd7, 0x2a, 0x28],
    ),
    guid(
        0x6fda83a7,
        0xb84c,
        0x4e38,
        [0x9a, 0xc8, 0xc7, 0xbd, 0x22, 0x01, 0x6b, 0x3d],
    ),
    guid(
        0x8754318e,
        0xd3a9,
        0x4541,
        [0x98, 0xcf, 0x64, 0x5b, 0x50, 0xdc, 0x48, 0x74],
    ),
    guid(
        0x55050859,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    guid(
        0xc3827890,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
struct Allocator {
    object: Object,
    kind: u32,
}

/// The layout the title's inlined code reads.
#[repr(C)]
struct List {
    object: Object,
    kind: u32,
    /// The put pointer, then the plain, draw, API and unbiased API limits:
    /// all zero, so every inline check fails.
    put: [u64; 5],
    reserved: [u32; 64],
    /// State the inline code keeps for building packets; unused by us.
    graphics_root_headers: [u32; 128],
    compute_root_headers: [u32; 128],
    pipeline_shadow: [u32; 8],
    /// Newer titles' lists are larger: the title's state flush
    /// (title+0x32786) copies a pipeline's 32 bytes to +0x544..+0x564 and
    /// tests +0x548, so its layout runs past 0x560. Its size is unknown;
    /// this keeps our fields clear of whatever the title writes there.
    newer: [u32; 256],
    /// Ours, after the console layout: memory handed out by
    /// [`allocate_upload`], kept until the list is reset; the host list the
    /// calls record into (decision 0007), and the draw state the title set.
    uploads: std::sync::Mutex<Vec<Upload>>,
    #[cfg(not(windows))]
    vk_state: std::sync::Mutex<state::VkListState>,
    #[cfg(windows)]
    host: Option<crate::host::HostList>,
    #[cfg(windows)]
    state: std::sync::Mutex<crate::draw::State>,
    /// The parts of the recording before `host`, in order, each closed: the
    /// list is cut at its waits for memory values ([`cut`]).
    #[cfg(windows)]
    earlier: Vec<Part>,
    /// The waits recorded before the first work of `host`: the queue stands
    /// at them before it runs `host`.
    #[cfg(windows)]
    gate: Vec<ValueWait>,
    /// With `VICTORY_THIN=1`, of a list the title has: what it wrote down
    /// ([`thin`]; then there is no `host`).
    #[cfg(windows)]
    thin: thin::Front,
}

#[cfg(not(windows))]
struct VkResource(This);

#[cfg(not(windows))]
impl VkResource {
    fn retain(this: This) -> Self {
        object::add_ref(this);
        Self(this)
    }
}

#[cfg(not(windows))]
impl Drop for VkResource {
    fn drop(&mut self) {
        object::release_interface(self.0);
    }
}

#[cfg(not(windows))]
struct VkIndexBuffer {
    resource: VkResource,
    offset: u64,
    size: u32,
    format: u32,
}

#[cfg(not(windows))]
struct VkVertexBuffer {
    resource: VkResource,
    slot: u32,
    address: u64,
    offset: u64,
    size: u32,
    stride: u32,
}

#[cfg(not(windows))]
struct VkPipelineRef(This);

#[cfg(not(windows))]
impl VkPipelineRef {
    fn retain(this: This) -> Self {
        object::add_ref(this);
        Self(this)
    }
}

#[cfg(not(windows))]
impl Drop for VkPipelineRef {
    fn drop(&mut self) {
        object::release_interface(self.0);
    }
}

/// One part of a title list cut at its waits: the waits the queue stands
/// at, then the host list that runs once they are met.
#[cfg(windows)]
struct Part {
    waits: Vec<ValueWait>,
    host: crate::host::HostList,
}
const _: () = assert!(offset_of!(List, put) == 0x18);
const _: () = assert!(offset_of!(List, pipeline_shadow) + 32 == 0x560);

/// Runs `f` with the host list and draw state of a title list, if there
/// is a host GPU.
#[cfg(windows)]
pub(crate) fn with_state(
    this: This,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State),
) {
    let Some(list) = host_list(this) else { return };
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // SAFETY: the title passes one of our lists.
    let state = unsafe { &(*this.cast::<List>()).state };
    f(list, &mut state.lock().unwrap_or_else(|e| e.into_inner()));
    #[cfg(feature = "diagnostics")]
    crate::copystat::recorded(started);
}

/// The submission of `lists` has run: each gives its descriptor tables'
/// slots back ([`crate::draw::State::tables_done`]). A list cut at waits
/// keeps them: its state goes with its last part.
#[cfg(windows)]
pub(crate) fn tables_done(lists: &[This]) {
    for &this in lists {
        if this.is_null() {
            continue;
        }
        // SAFETY: the title passes our lists.
        let list = unsafe { &*this.cast::<List>() };
        if list.earlier.is_empty() {
            list.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .tables_done();
        }
    }
}

/// The host list behind a title list, if there is a host GPU.
#[cfg(windows)]
pub(crate) fn host_list<'a>(this: This) -> Option<&'a crate::host::HostList> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes one of our lists.
    unsafe { (*this.cast::<List>()).host.as_ref() }
}

/// The host side of a submitted list, taken from it: a queue that waits
/// for a fence runs it later, and the title may reset the list meanwhile.
/// With it go the upload memory and the dynamic descriptor slots its
/// commands name, kept until it has run.
#[cfg(windows)]
pub(crate) struct Detached {
    host: crate::host::HostList,
    _uploads: Vec<Upload>,
    _state: crate::draw::State,
}

#[cfg(windows)]
impl Detached {
    pub(crate) fn host(&self) -> &crate::host::HostList {
        &self.host
    }

    /// Releases this list's dynamic descriptor slots once its GPU submission
    /// has completed, without waiting for the full `bury_lag` (64 submissions)
    /// allocator delay: preventing dynamic slot exhaustion at ~10k draws/frame.
    pub(crate) fn release_tables(&mut self) {
        self._state.tables_done();
    }
}

/// A host list that has run and waits to be used again, and the bytes of
/// upload memory it keeps.
#[cfg(windows)]
struct Idle(crate::host::HostList, u64);

// SAFETY: D3D12 objects are free-threaded, and an idle list is touched by
// nobody until it is taken out again.
#[cfg(windows)]
unsafe impl Send for Idle {}

/// Host lists that have run, reset and ready to record: the host side of
/// a list a queue held, or of a part of a list cut at a wait, is taken
/// from the title's list at its submission, and the title's list needs
/// another. Each was made new and thrown away after its run: a hundred a
/// frame in gameplay, each two command allocators and two lists, and for
/// four in ten a budget and an argument buffer (run 61: "104 host lists
/// made 21.2 ms" a frame, and the graphics kernel's time to free them).
#[cfg(windows)]
static IDLE: std::sync::Mutex<(Vec<Idle>, u64)> = std::sync::Mutex::new((Vec::new(), 0));

/// The most host lists kept idle (128 were too few: flights land several at
/// a time, so lists were thrown away and others made in the same frame, with
/// their preludes and buffers, 12 % of the submitting thread in the opening,
/// profile cpu-1), and the most upload memory they may keep
/// between them (a list keeps scratch chunks over a reset only while lists
/// do not share them, `VICTORY_SCRATCH_POOL=0`).
#[cfg(windows)]
const IDLE_MOST: (usize, u64) = (512, 256 << 20);

/// Whether host lists that have run are used again (on by default;
/// `VICTORY_LIST_POOL=0`: each is made new and thrown away, as before).
#[cfg(windows)]
fn pools() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_LIST_POOL").is_none_or(|v| v != "0"))
}

/// A host list open for recording: one that has run, as a title's list is
/// after its reset, or a new one.
#[cfg(windows)]
fn fresh_list() -> Option<crate::host::HostList> {
    let idle = {
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        let taken = idle.0.pop();
        if let Some(Idle(_, bytes)) = &taken {
            idle.1 -= bytes;
        }
        taken
    };
    match idle {
        Some(Idle(list, _)) => Some(list),
        None => crate::host::host().and_then(|h| h.new_list().ok()),
    }
}

/// The host sides of lists whose submission has run (submissions are
/// waited for; `ran` names the ones it ran, by their place in `lists`):
/// what they held is let go, as before, and the host lists are reset and
/// kept for [`fresh_list`].
#[cfg(windows)]
pub(crate) fn recycle(lists: Vec<Detached>, ran: &[usize]) {
    if !pools() {
        return;
    }
    for (
        i,
        Detached {
            host,
            _uploads,
            _state,
        },
    ) in lists.into_iter().enumerate()
    {
        // The descriptor slots and the upload memory its commands named.
        drop(_state);
        drop(_uploads);
        if !ran.contains(&i)
            || IDLE.lock().unwrap_or_else(|e| e.into_inner()).0.len() >= IDLE_MOST.0
        {
            continue;
        }
        // As the title's reset does: what the list kept for its commands
        // goes, its allocators stay.
        host.reset();
        let bytes = host.scratch_kept();
        let mut idle = IDLE.lock().unwrap_or_else(|e| e.into_inner());
        if idle.0.len() < IDLE_MOST.0 && idle.1 + bytes <= IDLE_MOST.1 {
            idle.0.push(Idle(host, bytes));
            idle.1 += bytes;
        }
    }
}

/// A wait for a memory value recorded into list `this`, with waits cut
/// into lists (`crate::queue::cuts`). On the console the queue runs the
/// list up to the wait, stands there until the value is in memory, and
/// runs on; the list's bottom-of-pipe writes before the wait are done by
/// then, and other queues may be waiting for exactly those. So the
/// recording is cut here: the host list so far is closed and kept as a
/// part of its own ([`Part`]), the title's calls record into a new host
/// list from here on, and the wait stands before that one. A submission
/// then gives the queue the parts in order ([`detach_parts`]).
///
/// A wait before any work (the first call after a reset, or a wait right
/// after another) cuts nothing: it joins the waits before the current
/// host list.
/// shortcut: a bottom-of-pipe write is done when its part has run, not at
/// its place in the part: a queue waiting for it starts later than on the
/// console, never earlier, and nothing can wait for itself that way (a
/// part has no wait after its first work).
#[cfg(windows)]
fn cut(this: This, wait: ValueWait) {
    if this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time and is not submitted while it records.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    let Some(current) = list.host.as_ref() else {
        return;
    };
    if current.untouched() {
        list.gate.push(wait);
        return;
    }
    let Some(fresh) = fresh_list() else {
        // shortcut: without a new host list the wait stands before the part
        // it was recorded in.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                "no host list for the part after a wait: the wait moves to the part's start"
            )
        });
        list.gate.push(wait);
        return;
    };
    current.close();
    static CUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if CUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
        tracing::info!(
            parts = list.earlier.len() + 2,
            "a list is cut at a wait for a memory value"
        );
    }
    if let Some(done) = list.host.replace(fresh) {
        let waits = std::mem::replace(&mut list.gate, vec![wait]);
        list.earlier.push(Part { waits, host: done });
    }
    // What the title set so far, on the new host list.
    if let Some(host) = list.host.as_ref() {
        list.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replay(host);
    }
}

/// Whether list `this` recorded a wait for a memory value (with waits cut
/// into lists).
#[cfg(windows)]
pub(crate) fn cut_list(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    // SAFETY: one of our lists, closed and submitted: nothing records
    // into it.
    let list = unsafe { &*this.cast::<List>() };
    !list.earlier.is_empty() || !list.gate.is_empty()
}

/// What a queue is given for submitted lists that were cut at their waits:
/// the waits it stands at, the host lists it runs once they are met, and
/// the order those run in.
#[cfg(windows)]
pub(crate) type Parts = Vec<(Vec<ValueWait>, Vec<Detached>, Vec<usize>)>;

/// Takes the host sides of the submitted `lists`, part by part ([`cut`]),
/// and leaves each list a new, closed host list for its next reset, as
/// [`detach`] does. What comes back is in the order the queue runs it: a
/// new entry starts at every part that has waits; host lists without
/// waits join the entry before them. The list's upload memory and draw
/// state (its dynamic descriptor slots) go with its last part, which runs
/// last.
/// shortcut: a list the submission names a second time runs again only if
/// it has one part and that part is in the entry being filled; otherwise
/// the second naming is dropped (logged once).
#[cfg(windows)]
pub(crate) fn detach_parts(lists: &[This]) -> Parts {
    let mut parts: Parts = vec![(Vec::new(), Vec::new(), Vec::new())];
    // The lists taken: where its one host list is (entry, place), or none
    // for a list of several parts.
    let mut seen: Vec<(This, Option<(usize, usize)>)> = Vec::new();
    for &this in lists {
        if this.is_null() {
            continue;
        }
        if let Some(&(_, at)) = seen.iter().find(|(t, _)| *t == this) {
            match at {
                Some((entry, place)) if entry + 1 == parts.len() => parts[entry].2.push(place),
                _ => {
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| {
                        tracing::warn!("a list named twice by a submission that waits for memory values runs once")
                    });
                }
            }
            continue;
        }
        let Some(fresh) = fresh_list() else {
            continue;
        };
        // A new host list is open; the title's next call on its list is a
        // reset, which wants it closed.
        fresh.close();
        // SAFETY: one of our lists, closed and submitted: nothing records
        // into it until the title resets it.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let Some(host) = list.host.replace(fresh) else {
            continue;
        };
        let earlier = std::mem::take(&mut list.earlier);
        let gate = std::mem::take(&mut list.gate);
        let uploads = std::mem::take(&mut *list.uploads.lock().unwrap_or_else(|e| e.into_inner()));
        let state = std::mem::take(&mut *list.state.lock().unwrap_or_else(|e| e.into_inner()));
        let single = earlier.is_empty() && gate.is_empty();
        let mut pieces: Vec<(Vec<ValueWait>, Detached)> = earlier
            .into_iter()
            .map(|part| {
                (
                    part.waits,
                    Detached {
                        host: part.host,
                        _uploads: Vec::new(),
                        _state: Default::default(),
                    },
                )
            })
            .collect();
        pieces.push((
            gate,
            Detached {
                host,
                _uploads: uploads,
                _state: state,
            },
        ));
        let mut last = None;
        for (waits, detached) in pieces {
            if !waits.is_empty() {
                parts.push((waits, Vec::new(), Vec::new()));
            }
            let entry = parts.len() - 1;
            let (_, taken, order) = &mut parts[entry];
            let place = taken.len();
            order.push(place);
            taken.push(detached);
            last = Some((entry, place));
        }
        seen.push((this, if single { last } else { None }));
    }
    // (The first entry is empty if the first list begins with a wait.)
    parts.retain(|(_, taken, _)| !taken.is_empty());
    parts
}

/// Takes the host sides of submitted lists (each once, however often the
/// submission names it) and leaves each list a new, closed host list for
/// its next reset: what was taken, and which of them run in what order.
#[cfg(windows)]
pub(crate) fn detach(lists: &[This]) -> (Vec<Detached>, Vec<usize>) {
    let mut taken: Vec<(This, Detached)> = Vec::new();
    let mut order = Vec::new();
    for &this in lists {
        if this.is_null() {
            continue;
        }
        if let Some(i) = taken.iter().position(|(t, _)| *t == this) {
            order.push(i);
            continue;
        }
        let Some(fresh) = fresh_list() else {
            continue;
        };
        // A new host list is open; the title's next call on its list is a
        // reset, which wants it closed.
        fresh.close();
        let list = this.cast_mut().cast::<List>();
        // SAFETY: one of our lists, closed and submitted: nothing records
        // into it until the title resets it.
        let (host, uploads, state) = unsafe {
            let Some(host) = (*list).host.replace(fresh) else {
                continue;
            };
            let uploads =
                std::mem::take(&mut *(*list).uploads.lock().unwrap_or_else(|e| e.into_inner()));
            let state =
                std::mem::take(&mut *(*list).state.lock().unwrap_or_else(|e| e.into_inner()));
            (host, uploads, state)
        };
        order.push(taken.len());
        taken.push((
            this,
            Detached {
                host,
                _uploads: uploads,
                _state: state,
            },
        ));
    }
    (taken.into_iter().map(|(_, d)| d).collect(), order)
}

pub(crate) extern "win64" fn create_allocator(
    _: This,
    kind: u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    let allocator = Box::new(Allocator {
        object: Object::new(&ALLOCATOR_FUNCTIONS),
        kind,
    });
    object::hand_out(ALLOCATOR, allocator, iid, &ALLOCATOR_IIDS, out)
}

/// Lists start open, as in D3D12.
pub(crate) extern "win64" fn create_list(
    _: This,
    _nodes: u32,
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    new_list(kind, allocator, pipeline, iid, out)
}

/// The console's list creation: type, flags, node mask and barrier batch
/// size in a description.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ListDesc {
    kind: u32,
    flags: u32,
    nodes: u32,
    barrier_batch: u32,
}

pub(crate) extern "win64" fn create_list_x(
    _: This,
    desc: *const ListDesc,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "console command list");
    new_list(desc.kind, allocator, pipeline, iid, out)
}

/// `pipeline` is the list's initial pipeline (null: none), bound until the
/// title sets another, as after a reset.
fn new_list(
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    tracing::debug!(kind, "command list");
    #[cfg(windows)]
    if thin::on() {
        let mut list = boxed(kind, pipeline, true);
        list.thin.begin(kind, pipeline);
        return object::hand_out(LIST, list, iid, &LIST_IIDS, out);
    }
    object::hand_out(LIST, boxed(kind, pipeline, false), iid, &LIST_IIDS, out)
}

/// A list; with `thin` one whose calls are written down (it has no host list).
fn boxed(kind: u32, pipeline: This, thin: bool) -> Box<List> {
    #[cfg(not(windows))]
    let _ = thin;
    let list = Box::new(List {
        object: match (crate::device::newer(), thin) {
            (true, false) => Object::new(&NEWER_LIST_FUNCTIONS),
            (false, false) => Object::new(&LIST_FUNCTIONS),
            #[cfg(windows)]
            (true, true) => Object::new(&NEWER_THIN_FUNCTIONS),
            #[cfg(windows)]
            (false, true) => Object::new(&THIN_FUNCTIONS),
            #[cfg(not(windows))]
            _ => Object::new(&LIST_FUNCTIONS),
        },
        kind,
        put: [0; 5],
        reserved: [0; 64],
        graphics_root_headers: [0; 128],
        compute_root_headers: [0; 128],
        pipeline_shadow: [0; 8],
        newer: [0; 256],
        uploads: Default::default(),
        #[cfg(not(windows))]
        vk_state: std::sync::Mutex::new(state::VkListState::for_pipeline(pipeline)),
        #[cfg(windows)]
        host: crate::host::host()
            .filter(|_| !thin)
            .and_then(|h| match h.new_list() {
                Ok(list) => Some(list),
                Err(e) => {
                    tracing::warn!(error = %e, "no host command list");
                    None
                }
            }),
        #[cfg(windows)]
        state: {
            let mut state = crate::draw::State::default();
            state.set_pipeline(pipeline);
            std::sync::Mutex::new(state)
        },
        #[cfg(windows)]
        earlier: Vec::new(),
        #[cfg(windows)]
        gate: Vec::new(),
        #[cfg(windows)]
        thin: Default::default(),
    });
    #[cfg(not(windows))]
    let _ = pipeline;
    list
}

extern "win64" fn allocator_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &ALLOCATOR_IIDS).then_some(this);
    object::answer(ALLOCATOR, iid, found, out)
}
extern "win64" fn allocator_release(this: This) -> u32 {
    object::release_boxed::<Allocator>(this)
}
/// Nothing is recorded, so there is nothing to free.
extern "win64" fn allocator_reset(_: This) -> HRESULT {
    S_OK
}

extern "win64" fn list_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(LIST, iid, object::is(iid, &LIST_IIDS).then_some(this), out)
}
extern "win64" fn list_release(this: This) -> u32 {
    object::release_boxed::<List>(this)
}
extern "win64" fn list_type(this: This) -> u32 {
    // SAFETY: `this` is one of our lists.
    unsafe { (*this.cast::<List>()).kind }
}
extern "win64" fn close(this: This) -> HRESULT {
    let _called = crate::timeline::span("the title's Close");
    #[cfg(windows)]
    if let Some(host) = host_list(this) {
        host.close();
    }
    S_OK
}
extern "win64" fn reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    let _called = crate::timeline::span("the title's list Reset");
    // A wait recorded and never submitted goes with the recording.
    VALUE_WAITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|&(list, _)| list != this as usize);
    // Every submission of the list has run (submissions are waited for).
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // The parts of a recording that was cut and never submitted go with it
    // (a submission takes the parts it runs).
    #[cfg(windows)]
    {
        // SAFETY: the title passes one of our lists, and neither records
        // into it nor submits it during its reset.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        list.earlier.clear();
        list.gate.clear();
    }
    #[cfg(windows)]
    with_state(this, |host, state| {
        host.reset();
        state.reset(pipeline);
    });
    crate::pipeline::bound(pipeline);
    #[cfg(not(windows))]
    state::with_vk(this, |s| {
        s.commands.clear();
        s.pipeline = pipeline;
        s.graphics_root = crate::pipeline::root_signature(pipeline);
        s.compute_root = crate::pipeline::root_signature(pipeline);
        s.graphics_constants = [[0; 64]; 32];
        s.compute_constants = [[0; 64]; 32];
        s.graphics_root_args_set = false;
        s.compute_root_args_set = false;
        s.descriptor_heaps_set = false;
    });
    S_OK
}

/// A resource barrier as titles pass it: type, flags, then a resource and
/// either a subresource and two states (transition) or a second resource
/// (aliasing). The same layout as the host's.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Barrier {
    kind: u32,
    flags: u32,
    first: This,
    second: u64,
    last: u64,
}

/// The barrier on host resources, or `None` if it names a resource the host
/// GPU does not have (buffers so far).
#[cfg(windows)]
fn host_barrier(list: &crate::host::HostList, b: &Barrier) -> Option<Barrier> {
    use windows::core::Interface;
    let host = |r: This| crate::resource::host_resource(r).map(|h| h.as_raw().cast_const().cast());
    match b.kind {
        0 => {
            // A split barrier's first half: its second half transitions.
            const BEGIN_ONLY: u32 = 1;
            if b.flags & BEGIN_ONLY != 0 {
                return None;
            }
            // shortcut: whole resources, from the state the list tracked
            // (`HostList::transition`); subresources are not told apart.
            let wanted = crate::host::texture_state(b.last as u32);
            let (texture, before) = list.transition(b.first, wanted)?;
            Some(Barrier {
                kind: 0,
                flags: 0,
                first: texture.as_raw().cast_const().cast(),
                second: 0xffff_ffff | (u64::from(before) << 32),
                last: u64::from(crate::host::legal_state(texture, wanted)),
            })
        }
        1 => Some(Barrier {
            first: if b.first.is_null() {
                b.first
            } else {
                host(b.first)?
            },
            second: if b.second == 0 {
                0
            } else {
                host(b.second as This)? as u64
            },
            ..*b
        }),
        2 => Some(Barrier {
            first: if b.first.is_null() {
                b.first
            } else {
                // A depth texture's unordered access is its colour twin's
                // (the host gives the depth texture none): the barrier is
                // on the texture shaders write.
                match crate::resource::twin_resource(b.first) {
                    Some(twin) => twin.as_raw().cast_const().cast(),
                    None => host(b.first)?,
                }
            },
            ..*b
        }),
        _ => None,
    }
}

/// An unordered access barrier on every resource: earlier shader writes
/// finish before later work reads or writes.
const UAV_BARRIER: Barrier = Barrier {
    kind: 2,
    flags: 0,
    first: std::ptr::null(),
    second: 0,
    last: 0,
};

/// Returns the console's barrier "actions" (none).
extern "win64" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && !barriers.is_null()
    {
        if count > 0 {
            with_state(this, |_, state| state.synced());
        }
        // SAFETY: the title passes `count` barriers.
        let barriers = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
        let mut host: Vec<Barrier> = barriers
            .iter()
            .filter_map(|b| host_barrier(list, b))
            .collect();
        // Buffers have host copies, not resources the barrier can name:
        // a barrier on one waits for every shader write before it.
        if barriers.iter().any(|b| {
            b.kind != 1 && !b.first.is_null() && crate::resource::buffer_bytes(b.first).is_some()
        }) {
            host.push(UAV_BARRIER);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
        }
        if !host.is_empty() {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            const _: () = assert!(size_of::<Barrier>() == size_of::<D3D12_RESOURCE_BARRIER>());
            // SAFETY: the same layout; borrowed resource pointers, never
            // released through this slice.
            let host = unsafe {
                std::slice::from_raw_parts(
                    host.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                    host.len(),
                )
            };
            // SAFETY: an open list and live resources.
            unsafe { list.list.barriers(host) };
        }
    }
    #[cfg(not(windows))]
    if count > 0 {
        state::barrier(this);
    }
    #[cfg(not(windows))]
    let _ = barriers;
    0
}

/// Moves a title texture's host copy to `state` in the list, if needed.
#[cfg(windows)]
pub(crate) fn ensure_state(list: &crate::host::HostList, resource: This, state: u32) {
    use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
    if let Some((texture, before)) = list.transition(resource, state) {
        let state = crate::host::legal_state(texture, state);
        let barrier = crate::host::transition(texture, State(before as i32), State(state as i32));
        // SAFETY: an open list and a live texture (the list's states hold
        // it).
        unsafe { list.list.barriers(&[barrier]) };
    }
}

#[cfg(windows)]
const COPY_DEST: u32 = 0x400;
#[cfg(windows)]
const COPY_SOURCE: u32 = 0x800;

/// `len` bytes at `offset` of a title buffer, if they are inside it.
#[cfg(windows)]
fn buffer_range(buffer: This, offset: u64, len: u64) -> Option<*mut u8> {
    let (data, size) = crate::resource::buffer_bytes(buffer)?;
    let end = offset.checked_add(len)?;
    if end > size {
        tracing::warn!(offset, len, size, "copy outside its buffer");
        return None;
    }
    // SAFETY: inside the buffer, checked above.
    Some(unsafe { data.add(offset as usize) })
}

/// A copy of title memory that `list` records: on the card at its place in
/// the list ([`crate::host::HostList::place_copy`]), or at submission.
#[cfg(windows)]
fn buffer_copy(this: This, list: &crate::host::HostList, to: *mut u8, from: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    if list.place_copy(to as usize, from as usize, len) {
        with_state(this, |_, state| state.copied());
    } else {
        list.defer_copy(to, from, len);
    }
}

/// Buffer to buffer: both are host memory, copied at submission.
extern "win64" fn copy_buffer_region(
    this: This,
    dst: This,
    dst_offset: u64,
    src: This,
    src_offset: u64,
    len: u64,
) {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && let Some(to) = buffer_range(dst, dst_offset, len)
        && let Some(from) = buffer_range(src, src_offset, len)
    {
        buffer_copy(this, list, to, from, len as usize);
    }
    #[cfg(not(windows))]
    {
        state::copy_buffer(this, dst, dst_offset, src, src_offset, len);
    }
}

/// Whether one of two resources is a target in a stand-in format and the
/// other is not ([`crate::resource::target_format`]): their texels differ
/// in size, so the host cannot copy between them (logged once).
#[cfg(windows)]
fn unlike(dst: This, src: This) -> bool {
    let unlike = crate::resource::stands_in(dst) != crate::resource::stands_in(src);
    if unlike {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                ?dst,
                ?src,
                "copy between a stand-in target and title-format texels skipped"
            )
        });
    }
    unlike
}

/// Copies left out because both sides were one host texture
/// ([`copy_resource`], [`copy_texture_region`]), since the start.
#[cfg(windows)]
pub(crate) static SELF_COPIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

extern "win64" fn copy_resource(this: This, dst: This, src: This) {
    #[cfg(windows)]
    {
        let Some(list) = host_list(this) else {
            return;
        };
        if let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        ) {
            if unlike(dst, src) {
                return;
            }
            // Two title textures over the same memory have one host
            // texture between them: the copy would be of that texture onto
            // itself, which the host does not allow, and it would change
            // nothing. It was recorded all the same, with the texture left
            // in the source state as the copy's destination (run 205's
            // debug layer: "CopyResource with its destination in the
            // COPY_SOURCE state", 37 times, a 2560x1440 depth texture).
            // Only the two state changes and the copy are left out: what
            // is noted of the textures stays as it was. After
            // triippywhale 6e502b3b.
            let same =
                windows::core::Interface::as_raw(to) == windows::core::Interface::as_raw(from);
            // A source the title fills itself is uploaded first (upstream
            // PR #671): a copy read whatever the host texture held.
            if crate::texture::title_written(from) {
                crate::texture::upload(list, src, from);
            }
            // Depth textures shaders also write: what they wrote, first.
            list.twin_use(dst, false, true);
            list.twin_use(src, false, false);
            // A destination made level by level gets its levels' memory
            // ahead of this list (`crate::tiles`).
            crate::texture::card_writes(list, dst, to, None);
            crate::texture::host_written(dst);
            if same {
                SELF_COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| {
                    tracing::info!(
                        ?dst,
                        ?src,
                        "a copy between two title textures that share one host texture is left out: the first one"
                    );
                });
                return;
            }
            ensure_state(list, dst, COPY_DEST);
            ensure_state(list, src, COPY_SOURCE);
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("copy resource {src:?} to {dst:?}"));
            // SAFETY: an open list and live textures.
            unsafe { list.list.CopyResource(to, from) };
        } else if let (Some((to, a)), Some((from, b))) = (
            crate::resource::buffer_bytes(dst),
            crate::resource::buffer_bytes(src),
        ) {
            buffer_copy(this, list, to, from, a.min(b) as usize);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, src);
}

extern "win64" fn copy_resource_x(this: This, dst: This, src: This, _flags: u32) {
    copy_resource(this, dst, src);
}

/// A copy location as titles pass it, laid out as the host's: a resource,
/// then a subresource index (type 0) or a placed footprint (type 1).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CopyLocation {
    resource: This,
    kind: u32,
    footprint: crate::resource::PlacedFootprint,
}

/// Texture to texture on the GPU; buffer to texture through an upload
/// buffer filled at submission. Texture to buffer (read back) is not done
/// yet.
extern "win64" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::{D3D12_BOX, D3D12_TEXTURE_COPY_LOCATION};
        use windows::core::Interface;
        const FOOTPRINT: u32 = 1;
        // SAFETY: the title passes both locations (null is tolerated).
        let (Some(list), Some(&dst), Some(&src)) =
            (host_list(this), unsafe { dst.as_ref() }, unsafe {
                src.as_ref()
            })
        else {
            return;
        };
        let Some(to) = crate::resource::host_resource(dst.resource) else {
            // Texture to buffer: a read back. The list copies the texels
            // into a host buffer of ours; once it has run they go to the
            // title's buffer (`HostList::defer_read_back`).
            // The title reads two tiny float targets back every frame (5x1
            // and 1x1 RGBA32F, 80 and 16 bytes: run 90), and read a buffer
            // nobody wrote. `VICTORY_READ_BACK=0` leaves them unmade, as
            // before.
            static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            let made = read_back(list, dst, x, y, z, src, source_box);
            if n <= 16 || n.is_multiple_of(4096) || made.is_err() {
                static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if made.is_err() && REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 16
                {
                    return;
                }
                let source = crate::resource::host_resource(src.resource).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!(
                        "{}x{} f{} mips {}",
                        d.Width, d.Height, d.Format.0, d.MipLevels
                    )
                });
                tracing::info!(
                    copies = n,
                    made = ?made,
                    source = ?source,
                    source_kind = src.kind,
                    destination_kind = dst.kind,
                    destination_offset = dst.footprint.offset,
                    destination_bytes = ?dst.footprint.bytes(),
                    "a texture to buffer copy (a read back)"
                );
            }
            return;
        };
        if unlike(dst.resource, src.resource) {
            return;
        }
        let mut from = src;
        // Both sides are the same subresource of one host texture (set below).
        let mut same = false;
        let _upload; // keeps the source alive while this call records it
        #[cfg(feature = "diagnostics")]
        let mut read = None;
        if src.kind == FOOTPRINT {
            let (Some(host), Some(bytes)) = (crate::host::host(), src.footprint.bytes()) else {
                return;
            };
            let Some(data) = buffer_range(src.resource, src.footprint.offset, bytes) else {
                return;
            };
            let buffer = match list.place_source(data as usize, bytes as usize) {
                // What shaders wrote to it, at this place of the list.
                Some(buffer) => buffer,
                None => {
                    let Some((buffer, staging)) = list.upload(host, bytes) else {
                        return;
                    };
                    // The list owns this mapped D3D12 upload buffer. Wine can
                    // report its address as MEM_FREE, so use the host-upload
                    // path.
                    list.defer_fill_buffer(&buffer, staging, data, bytes as usize);
                    buffer
                }
            };
            from.resource = buffer.as_raw().cast_const().cast();
            from.footprint.offset = 0;
            #[cfg(feature = "diagnostics")]
            {
                // SAFETY: a live buffer.
                read = Some((unsafe { buffer.GetGPUVirtualAddress() }, bytes));
            }
            _upload = buffer;
        } else {
            let Some(texture) = crate::resource::host_resource(src.resource) else {
                return;
            };
            // The same subresource of one host texture on both sides (two
            // title textures over one memory): not a copy the host allows.
            // The states and the copy are left out below; the rest is
            // noted as before.
            same = texture.as_raw() == to.as_raw()
                && src.kind != FOOTPRINT
                && dst.kind != FOOTPRINT
                && src.footprint.offset as u32 == dst.footprint.offset as u32;
            list.twin_use(src.resource, false, false);
            if crate::texture::title_written(texture) {
                crate::texture::upload(list, src.resource, texture);
            }
            if !same {
                ensure_state(list, src.resource, COPY_SOURCE);
            }
            from.resource = texture.as_raw().cast_const().cast();
        }
        // A depth texture shaders also write: what they wrote, first (the
        // source above too).
        list.twin_use(dst.resource, false, true);
        // The first copy into a texture of the title's: what it does not
        // write is zeros, as in a texture that was an allocation of its own
        // (`VICTORY_COPY_OVER_TITLE=title`: what title memory holds, which
        // may be another texture's: specks on the waitress's forehead were
        // left in run n04). (The host
        // copy is cut from a block and held whatever lay there, and no
        // upload is made once a copy wrote it: the atlas the title copies
        // its baked decorations into, a 2048x2048 BC3 texture of which a
        // bake writes 256x256 at most, was drawn over a character's face
        // with other textures' bytes wherever nothing was baked, runs n01 and
        // textures-1.)
        static OVER: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
        let over =
            *OVER.get_or_init(
                || match std::env::var("VICTORY_COPY_OVER_TITLE").as_deref() {
                    Ok("0") => 0,
                    Ok("title") => 1,
                    _ => 2,
                },
            );
        if over != 0
            && crate::texture::title_written(to)
            && !crate::texture::host_wrote(dst.resource as usize)
        {
            // One a list uploaded, or a draw sampled, holds the title's.
            if over == 2
                && !list.used(dst.resource as usize)
                && !crate::texture::is_staged(dst.resource)
            {
                if let Some(host) = crate::host::host() {
                    ensure_state(list, dst.resource, COPY_DEST);
                    let _ = list.first_use(dst.resource as usize);
                    crate::texture::zeros(list, host, to);
                }
            } else {
                crate::texture::upload(list, dst.resource, to);
            }
            // (Done before the title's copy writes over it.)
            if list.used(dst.resource as usize) {
                ensure_state(list, dst.resource, COPY_SOURCE);
            }
        }
        // A destination made level by level gets the level's memory ahead
        // of this list (`crate::tiles`): the title's bake copies each level
        // of its result into a block-compressed texture of that kind, and
        // a copy into a level without memory is dropped.
        crate::texture::card_writes(list, dst.resource, to, Some(dst.footprint.offset as u32));
        crate::texture::host_written(dst.resource);
        if same {
            SELF_COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        ensure_state(list, dst.resource, COPY_DEST);
        let mut to_location = dst;
        to_location.resource = to.as_raw().cast_const().cast();
        let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
        #[cfg(feature = "diagnostics")]
        {
            let text = || {
                // SAFETY: a live texture; the box is the title's or null.
                let (d, b) = unsafe { (to.GetDesc(), host_box.map(|b| *b)) };
                format!(
                    "copy to {:?} {}x{} f{} sub/kind {} at {x},{y},{z} from {:?} kind {} footprint {:?} box {b:?}",
                    dst.resource,
                    d.Width,
                    d.Height,
                    d.Format.0,
                    dst.kind,
                    src.resource,
                    src.kind,
                    (src.kind == FOOTPRINT).then_some(src.footprint)
                )
            };
            match read {
                Some(range) => list.note_read(text, range),
                None => list.note_op(text),
            }
        }
        const _: () =
            assert!(size_of::<CopyLocation>() == size_of::<D3D12_TEXTURE_COPY_LOCATION>());
        // SAFETY: an open list; both locations in the host's layout, naming
        // live resources; the box is the title's (same layout).
        unsafe {
            list.list.CopyTextureRegion(
                (&raw const to_location).cast(),
                x,
                y,
                z,
                (&raw const from).cast(),
                host_box,
            )
        };
    }
    #[cfg(not(windows))]
    let _ = (this, dst, x, y, z, src, source_box);
}

/// Records a texture to buffer copy (a read back) of [`copy_texture_region`]
/// into `list`, or says why not.
#[cfg(windows)]
#[allow(clippy::too_many_arguments)] // the method's own arguments
fn read_back(
    list: &crate::host::HostList,
    dst: CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: CopyLocation,
    source_box: *const [u32; 6],
) -> Result<(), &'static str> {
    use windows::Win32::Graphics::Direct3D12::D3D12_BOX;
    use windows::core::Interface;
    const FOOTPRINT: u32 = 1;
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_READ_BACK").is_none_or(|v| v != "0")) {
        return Err("switched off");
    }
    if dst.kind != FOOTPRINT || src.kind == FOOTPRINT {
        return Err("not a texture subresource into a placed footprint");
    }
    if (x, y, z) != (0, 0, 0) {
        return Err("a destination corner other than the footprint's");
    }
    let host = crate::host::host().ok_or("no host")?;
    let (footprint, [size, row, rows, pitch]) =
        dst.footprint.host_rows().ok_or("an unknown format")?;
    // The title's buffer holds every row at its own pitch.
    let bytes = pitch * (rows - 1) + row;
    let data = buffer_range(dst.resource, dst.footprint.offset, bytes)
        .ok_or("a destination outside its buffer")?;
    let texture = crate::resource::host_resource(src.resource).ok_or("no host texture")?;
    let buffer = host.read_back_buffer(size).ok_or("no read-back buffer")?;
    // As a texture source of any copy: what shaders wrote to a depth twin
    // and what the title wrote itself first, then the state.
    list.twin_use(src.resource, false, false);
    if crate::texture::title_written(texture) {
        crate::texture::upload(list, src.resource, texture);
    }
    ensure_state(list, src.resource, COPY_SOURCE);
    let mut from = src;
    from.resource = texture.as_raw().cast_const().cast();
    let mut to = dst;
    to.resource = buffer.as_raw().cast_const().cast();
    to.footprint = footprint;
    let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
    #[cfg(feature = "diagnostics")]
    list.note_op(|| {
        format!(
            "read back of {:?} sub {} into buffer {:?}+{:#x}: {rows} rows of {row} bytes",
            src.resource, src.footprint.offset as u32, dst.resource, dst.footprint.offset
        )
    });
    // SAFETY: an open list; both locations in the host's layout (asserted
    // in `copy_texture_region`), naming a live texture and our buffer, which
    // the list keeps until it is reset; the box is the title's.
    unsafe {
        list.list.CopyTextureRegion(
            (&raw const to).cast(),
            0,
            0,
            0,
            (&raw const from).cast(),
            host_box,
        )
    };
    list.defer_read_back(buffer, data, [row as usize, rows as usize, pitch as usize]);
    Ok(())
}

#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "win64" fn copy_texture_region_x(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

extern "win64" fn resolve(
    this: This,
    dst: This,
    dst_sub: u32,
    src: This,
    src_sub: u32,
    format: u32,
) {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        )
    {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_RESOLVE_MODE_AVERAGE, ID3D12GraphicsCommandList1,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
        use windows::core::Interface;
        const RESOLVE_DEST: u32 = 0x1000;
        const RESOLVE_SOURCE: u32 = 0x2000;
        if unlike(dst, src) {
            return;
        }
        // Depth textures shaders also write: what they wrote, first.
        list.twin_use(dst, false, true);
        list.twin_use(src, false, false);
        // As for a copy (`crate::tiles`).
        crate::texture::card_writes(list, dst, to, Some(dst_sub));
        ensure_state(list, dst, RESOLVE_DEST);
        ensure_state(list, src, RESOLVE_SOURCE);
        crate::texture::host_written(dst);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("resolve {src:?} to {dst:?} format {format}"));
        // SAFETY: an open list and live textures; the region is inside both.
        unsafe {
            let (a, b) = (to.GetDesc(), from.GetDesc());
            let format = if crate::resource::stands_in(dst) {
                a.Format
            } else {
                DXGI_FORMAT(format as i32)
            };
            if (a.Width, a.Height) == (b.Width, b.Height) {
                list.list
                    .ResolveSubresource(to, dst_sub, from, src_sub, format);
            } else if let Ok(list1) = list.list.cast::<ID3D12GraphicsCommandList1>() {
                // The console clips a larger source to the destination.
                let rect = RECT {
                    left: 0,
                    top: 0,
                    right: a.Width.min(b.Width) as i32,
                    bottom: a.Height.min(b.Height) as i32,
                };
                list1.ResolveSubresourceRegion(
                    to,
                    dst_sub,
                    0,
                    0,
                    from,
                    src_sub,
                    Some(&rect),
                    format,
                    D3D12_RESOLVE_MODE_AVERAGE,
                );
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (this, dst, dst_sub, src, src_sub, format);
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Rect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

extern "win64" fn clear_rtv(
    this: This,
    handle: u64,
    color: *const [f32; 4],
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    {
        let (Some(list), Some(record)) = (host_list(this), crate::descriptor::rtv_record(handle))
        else {
            return;
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return;
        };
        // SAFETY: the title passes four floats (null is tolerated).
        let Some(color) = (unsafe { color.as_ref() }) else {
            return;
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        const RENDER_TARGET: u32 = 0x4;
        let rtv = host.rtv(Some(texture), record.desc().as_ref());
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            if let Some((_, before)) = list.transition(record.resource, RENDER_TARGET) {
                use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_STATES as State;
                list.list.ResourceBarrier(&[crate::host::transition(
                    texture,
                    State(before as i32),
                    State(RENDER_TARGET as i32),
                )]);
            }
            list.list.ClearRenderTargetView(rtv, color, rects);
        }
    }
    #[cfg(not(windows))]
    {
        let (Some(record), Some(rgba)) = (crate::descriptor::rtv_record(handle), unsafe {
            color.as_ref()
        }) else {
            return;
        };
        let rects: Vec<_> = if count == 0 || rects.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(rects, count as usize) }
                .iter()
                .map(|r| (r.left, r.top, r.right, r.bottom))
                .collect()
        };
        state::clear_color(this, record.resource, *rgba, &rects);
    }
}

/// `ClearDepthStencilView(handle, flags, depth, stencil, count, rects)`;
/// flags: 1 depth, 2 stencil.
extern "win64" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    #[cfg(windows)]
    {
        use windows::Win32::Graphics::Direct3D12::D3D12_CLEAR_FLAGS;
        let (Some(list), Some(record)) = (host_list(this), crate::descriptor::dsv_record(handle))
        else {
            return;
        };
        let (Some(texture), Some(host)) = (
            crate::resource::host_resource(record.resource),
            crate::host::host(),
        ) else {
            return;
        };
        let rects = (count > 0 && !rects.is_null()).then(|| {
            // SAFETY: the title passes `count` rectangles, laid out as the host's.
            unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
        });
        const DEPTH_WRITE: u32 = 0x10;
        // A depth texture shaders also write: what they wrote, first (the
        // clear may be of one slice or of some rectangles).
        list.twin_use(record.resource, false, true);
        ensure_state(list, record.resource, DEPTH_WRITE);
        if crate::resource::depth_and_unordered(record.resource) {
            crate::resource::DEPTH_UNORDERED[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let dsv = host.dsv(texture, record.depth_desc().as_ref());
        // SAFETY: an open list, a fresh view of a live texture.
        unsafe {
            list.list.ClearDepthStencilView(
                dsv,
                D3D12_CLEAR_FLAGS(flags as i32 & 3),
                depth,
                stencil,
                rects,
            )
        };
    }
    #[cfg(not(windows))]
    {
        let Some(record) = crate::descriptor::dsv_record(handle) else {
            return;
        };
        let rects: Vec<_> = if count == 0 || rects.is_null() {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(rects, count as usize) }
                .iter()
                .map(|r| (r.left, r.top, r.right, r.bottom))
                .collect()
        };
        state::clear_depth(
            this,
            record.resource,
            flags & 3,
            depth,
            u32::from(stencil),
            &rects,
        );
    }
}

/// `CopyMemoryToMemoryX(destination, source, size, flags)`: GPU addresses
/// are title memory, copied at submission like buffer copies (if mapped).
extern "win64" fn copy_memory(this: This, dst: u64, src: u64, len: u64, _flags: u32) {
    #[cfg(windows)]
    if let Some(list) = host_list(this)
        && dst != 0
        && src != 0
    {
        let len = len as usize;
        if list.place_copy(dst as usize, src as usize, len) {
            with_state(this, |_, state| state.copied());
            return;
        }
        list.defer(move || {
            if crate::texture::committed(src as *const u8, len)
                && crate::texture::committed(dst as *const u8, len)
            {
                // SAFETY: both ranges are committed title memory.
                unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, len) };
            }
        });
    }
    #[cfg(not(windows))]
    state::copy_memory(this, dst, src, len);
}

/// `DriverHintX(feature, value)`: no hints for the host.
extern "win64" fn driver_hint(_: This, _feature: u64, _value: u64) -> u64 {
    0
}

/// `DispatchX(x, y, z, flags)`: a dispatch with console flags, of which the
/// host follows one: the counts are threads, not groups (`draw.rs`
/// `THREAD_DIMENSIONS`; the ray-tracing structure builder dispatches this way).
extern "win64" fn dispatch_x(this: This, x: u32, y: u32, z: u32, flags: u32) {
    count_dispatch();
    #[cfg(windows)]
    with_state(this, |list, s| s.dispatch(list, x, y, z, flags));
    #[cfg(not(windows))]
    let _ = (this, x, y, z, flags);
}

/// `BeginQuery`/`EndQuery(heap, type, index)`: queries are answered when
/// resolved.
extern "win64" fn query_mark(_: This, _heap: This, _kind: u32, _index: u32) {}

/// `ResolveQueryData(heap, type, first, count, buffer, offset)`: writes
/// each query's result into the buffer once the list has run. Timestamps
/// (type 2) are the GPU clock then; occlusion counts (0) say a million
/// samples passed and binary occlusion (1) visible, so nothing is culled
/// by a query.
/// shortcut: no query runs on the host GPU; results are plausible values,
/// not measured ones (time spans come out as the submission's length).
extern "win64" fn resolve_queries(
    this: This,
    _heap: This,
    kind: u32,
    _first: u32,
    count: u32,
    buffer: This,
    offset: u64,
) {
    const OCCLUSION: u32 = 0;
    const BINARY: u32 = 1;
    const TIMESTAMP: u32 = 2;
    const PIPELINE_STATISTICS: u32 = 3;
    let Some((data, size)) = crate::resource::buffer_bytes(buffer) else {
        return;
    };
    let (what, bytes) = match kind {
        OCCLUSION => (Written::Value(1 << 20), 8),
        BINARY => (Written::Value(1), 8),
        TIMESTAMP => (Written::GpuTimestamp, 8),
        PIPELINE_STATISTICS => (Written::Value(0), 88),
        _ => (Written::Value(0), 16),
    };
    let Some(end) = offset.checked_add(u64::from(count) * bytes) else {
        return;
    };
    if end > size {
        return;
    }
    for i in 0..u64::from(count) {
        // Wider results are written as 8-byte pieces.
        for piece in 0..bytes / 8 {
            // SAFETY: inside the buffer, checked above.
            let at = unsafe { data.add((offset + i * bytes + piece * 8) as usize) };
            let what = if piece == 0 { what } else { Written::Value(0) };
            defer_write(this, at as u64, what, 8);
        }
    }
}

/// IUnknown 3, object 4, device child 1, allocator 2.
static ALLOCATOR_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<ALLOCATOR, 24>());
    f[0] = allocator_query as *const ();
    f[2] = allocator_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = allocator_reset as *const (); // 0x40
    f[9] = object::ignore as *const (); // 0x48 allocation callback
    Table(f)
};

extern "win64" fn set_pipeline(this: This, pipeline: This) {
    crate::pipeline::bound(pipeline);
    #[cfg(windows)]
    with_state(this, |_, state| state.set_pipeline(pipeline));
    #[cfg(not(windows))]
    state::set_pipeline(this, pipeline);
}

#[cfg(not(windows))]
extern "win64" fn set_compute_root_signature(this: This, root: This) {
    state::compute_root_signature(this, root);
}
#[cfg(windows)]
extern "win64" fn set_compute_root_signature(_: This, _: This) {}

#[cfg(not(windows))]
extern "win64" fn set_graphics_root_signature(this: This, root: This) {
    state::graphics_root_signature(this, root);
}
#[cfg(windows)]
extern "win64" fn set_graphics_root_signature(_: This, _: This) {}

/// Pipeline syncs: waits for earlier work and cache flushes, at the top or
/// bottom of the pipe `(flags, control, address, size)`. The host orders
/// nothing between dispatches by itself: what shaders wrote is waited for
/// here as at the title's barriers (the ray-tracing structure builder has
/// no other wait between its stages).
/// (Arguments may be what earlier shaders wrote from here on:
/// `State::synced`.)
extern "win64" fn sync(this: This, flags: u32, control: u32, address: u64, size: u64) {
    #[cfg(windows)]
    {
        with_state(this, |_, state| state.synced());
        if let Some(list) = host_list(this) {
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            #[cfg(feature = "diagnostics")]
            {
                // The shapes of the title's calls, each once.
                static SEEN: std::sync::Mutex<Vec<(u32, u32, bool)>> =
                    std::sync::Mutex::new(Vec::new());
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                let shape = (flags, control, address == 0);
                if seen.len() < 64 && !seen.contains(&shape) {
                    seen.push(shape);
                    tracing::info!(
                        flags = format_args!("{flags:#x}"),
                        control = format_args!("{control:#x}"),
                        address = format_args!("{address:#x}"),
                        size = format_args!("{size:#x}"),
                        "a pipeline sync"
                    );
                }
                crate::copystat::add(crate::copystat::C::WaitsForGroups, 1);
            }
            // SAFETY: the same layout; no resource named.
            let barrier =
                unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
            // SAFETY: an open list.
            unsafe { list.list.barriers(&[barrier]) };
        }
    }
    let _ = (this, flags, control, address, size);
}

/// Reset with console flags `(allocator, pipeline, flags)`; the flags only
/// tune the console's command memory.
extern "win64" fn reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    reset(this, allocator, pipeline)
}

#[cfg(windows)]
use crate::upload::Upload;

/// The memory of [`allocate_upload`] where no host GPU reads it by address.
#[cfg(not(windows))]
struct Upload(Vec<u8>);

#[cfg(not(windows))]
impl Upload {
    fn new(len: usize) -> Option<Upload> {
        Some(Upload(vec![0; len]))
    }
    fn start(&mut self) -> *mut u8 {
        self.0.as_mut_ptr()
    }
}

/// Newer lists' 0x4a0 `(size, alignment) -> pointer`: memory the list
/// owns until it is reset, which the CPU writes and the GPU reads at the
/// same address; null on failure. The title's BVH builder puts
/// its instance descriptions there (and wrote through our old
/// `E_NOTIMPL` as a pointer).
extern "win64" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size)
        .ok()
        .and_then(|s| s.checked_add(align))
    else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let Some(mut block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let at = unsafe { start.add(start.align_offset(align)) };
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(block);
    at
}

/// Draw state the host has no use for (root signatures: ours come with
/// the pipeline; depth order and shading rate hints): any arguments,
/// nothing returned.
extern "win64" fn ignored_state(_: This) {}

/// The title's draw state (decision 0007, step 3), kept for its draws or
/// set on the host list at once. Without a host GPU these do nothing.
#[cfg(windows)]
mod state {
    use super::{This, with_state};
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(crate) struct VertexView {
        pub location: u64,
        pub size: u32,
        pub stride: u32,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(crate) struct IndexView {
        pub location: u64,
        pub size: u32,
        pub format: u32,
    }
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

    /// `count` items at `items`, or none.
    fn items<'a, T>(items: *const T, count: u32) -> &'a [T] {
        if items.is_null() || count == 0 {
            return &[];
        }
        // SAFETY: the title passes `count` items.
        unsafe { std::slice::from_raw_parts(items, count as usize) }
    }

    pub(super) extern "win64" fn topology(this: This, topology: u32) {
        with_state(this, |list, s| s.set_topology(list, topology));
    }
    pub(super) extern "win64" fn viewports(
        this: This,
        count: u32,
        viewports: *const D3D12_VIEWPORT,
    ) {
        // (Through the draw state, which keeps them for the host list
        // that continues this one after a cut: `State::replay`.)
        with_state(this, |list, s| {
            s.set_viewports(list, items(viewports, count))
        });
    }
    pub(super) extern "win64" fn scissors(this: This, count: u32, rects: *const RECT) {
        with_state(this, |list, s| s.set_scissors(list, items(rects, count)));
    }
    pub(super) extern "win64" fn blend_factor(this: This, factor: *const [f32; 4]) {
        with_state(this, |list, s| {
            // SAFETY: the title passes four floats or null.
            s.set_blend_factor(list, unsafe { factor.as_ref() })
        });
    }
    pub(super) extern "win64" fn stencil_ref(this: This, reference: u32) {
        with_state(this, |list, s| s.set_stencil_ref(list, reference));
    }
    pub(super) extern "win64" fn depth_bounds(this: This, min: f32, max: f32) {
        with_state(this, |list, s| s.set_depth_bounds(list, min, max));
    }
    pub(super) extern "win64" fn heaps(this: This, count: u32, heaps: *const This) {
        with_state(this, |_, s| s.set_heaps(items(heaps, count)));
    }
    pub(super) extern "win64" fn compute_table(this: This, slot: u32, handle: u64) {
        with_state(this, |_, s| s.set_table(true, slot, handle));
    }
    pub(super) extern "win64" fn graphics_table(this: This, slot: u32, handle: u64) {
        with_state(this, |_, s| s.set_table(false, slot, handle));
    }
    pub(super) extern "win64" fn compute_constant(this: This, slot: u32, value: u32, offset: u32) {
        with_state(this, |_, s| s.set_constants(true, slot, &[value], offset));
    }
    pub(super) extern "win64" fn graphics_constant(this: This, slot: u32, value: u32, offset: u32) {
        with_state(this, |_, s| s.set_constants(false, slot, &[value], offset));
    }
    pub(super) extern "win64" fn compute_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        with_state(this, |_, s| {
            s.set_constants(true, slot, items(values, count), offset)
        });
    }
    pub(super) extern "win64" fn graphics_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        with_state(this, |_, s| {
            s.set_constants(false, slot, items(values, count), offset)
        });
    }
    /// Root constant buffer, shader resource and unordered access views.
    pub(super) extern "win64" fn compute_view(this: This, slot: u32, address: u64) {
        with_state(this, |_, s| s.set_view(true, slot, address));
    }
    pub(super) extern "win64" fn graphics_view(this: This, slot: u32, address: u64) {
        with_state(this, |_, s| s.set_view(false, slot, address));
    }
    pub(super) extern "win64" fn index_buffer(this: This, view: *const IndexView) {
        // SAFETY: the title passes a view or null.
        with_state(this, |_, s| s.set_index_buffer(unsafe { view.as_ref() }));
    }
    pub(super) extern "win64" fn vertex_buffers(
        this: This,
        start: u32,
        count: u32,
        views: *const VertexView,
    ) {
        with_state(this, |_, s| {
            if views.is_null() {
                s.clear_vertex_buffers(start, count);
            } else {
                s.set_vertex_buffers(start, items(views, count));
            }
        });
    }
    /// `(count, handles, one range, depth)`: with one range, the handles
    /// follow the first at the render target view size (128 bytes).
    pub(super) extern "win64" fn targets(
        this: This,
        count: u32,
        handles: *const u64,
        one_range: i32,
        depth: *const u64,
    ) {
        let handles: Vec<u64> = if one_range != 0 && !handles.is_null() {
            // SAFETY: the title passes the first handle.
            let first = unsafe { *handles };
            (0..u64::from(count)).map(|i| first + 128 * i).collect()
        } else {
            items(handles, count).to_vec()
        };
        // SAFETY: the title passes a handle or null.
        let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
        with_state(this, |list, s| s.set_targets(list, &handles, depth));
    }
    pub(super) extern "win64" fn draw(
        this: This,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        super::count_draw();
        with_state(this, |list, s| {
            s.draw(list, vertices, instances, first, first_instance)
        });
    }
    pub(super) extern "win64" fn dispatch(this: This, x: u32, y: u32, z: u32) {
        super::count_dispatch();
        with_state(this, |list, s| s.dispatch(list, x, y, z, 0));
    }
    /// `DispatchMesh(x, y, z)` (the PC method of List6); the title's mesh
    /// programs take `x` groups only.
    pub(super) extern "win64" fn dispatch_mesh(this: This, x: u32, y: u32, z: u32) {
        super::count_draw();
        if y * z != 1 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!(x, y, z, "a mesh dispatch with y or z groups"));
        }
        with_state(this, |list, s| s.dispatch_mesh(list, x));
    }
    /// `DispatchMeshX(x, flags, indirect arguments, payload)`.
    /// shortcut: dispatches whose group count is in GPU memory (indirect)
    /// are dropped; make them ExecuteIndirect when the title uses them.
    pub(super) extern "win64" fn dispatch_mesh_x(
        this: This,
        x: u32,
        _flags: u64,
        indirect: u64,
        _payload: u64,
    ) {
        super::count_draw();
        if indirect != 0 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("indirect mesh dispatches dropped"));
            return;
        }
        with_state(this, |list, s| s.dispatch_mesh(list, x));
    }
    pub(super) extern "win64" fn draw_indexed(
        this: This,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        super::count_draw();
        with_state(this, |list, s| {
            s.draw_indexed(list, indices, instances, first, base, first_instance)
        });
    }
}

#[cfg(not(windows))]
pub(crate) mod state {
    use super::{List, Rect, This};
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(crate) struct VertexView {
        pub location: u64,
        pub size: u32,
        pub stride: u32,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub(crate) struct IndexView {
        pub location: u64,
        pub size: u32,
        pub format: u32,
    }
    #[derive(Clone, Copy, Default)]
    pub(crate) struct VkViewport {
        pub x: f32,
        pub y: f32,
        pub width: f32,
        pub height: f32,
        pub min_depth: f32,
        pub max_depth: f32,
    }
    pub(super) struct VkListState {
        pub pipeline: This,
        pub commands: Vec<VkCommand>,
        pub topology: u32,
        pub viewports: Vec<VkViewport>,
        pub scissors: Vec<Rect>,
        pub render_targets: [u64; 8],
        pub depth_target: u64,
        pub vertex_buffers: [Option<VertexView>; 16],
        pub index_buffer: Option<IndexView>,
        pub graphics_views: [u64; 32],
        pub compute_views: [u64; 32],
        pub graphics_constants: [[u32; 64]; 32],
        pub compute_constants: [[u32; 64]; 32],
        pub graphics_root: Option<crate::root::RootRef>,
        pub compute_root: Option<crate::root::RootRef>,
        pub graphics_root_args_set: bool,
        pub compute_root_args_set: bool,
        pub descriptor_heaps_set: bool,
    }
    pub(super) enum VkCommand {
        Barrier,
        ClearColor {
            resource: super::VkResource,
            color: [f32; 4],
            rects: Vec<(i32, i32, i32, i32)>,
        },
        ClearDepth {
            resource: super::VkResource,
            flags: u32,
            depth: f32,
            stencil: u32,
            rects: Vec<(i32, i32, i32, i32)>,
        },
        Draw {
            target: super::VkResource,
            pipeline: super::VkPipelineRef,
            count: u32,
            instances: u32,
            first: u32,
            first_instance: u32,
            base_vertex: i32,
            index_buffer: Option<super::VkIndexBuffer>,
            vertex_buffers: Vec<super::VkVertexBuffer>,
            push_constants: Vec<u32>,
            topology: u32,
            viewport: Option<VkViewport>,
            scissor: Option<Rect>,
            root: Option<crate::root::RootRef>,
            views: [u64; 32],
        },
        Dispatch {
            pipeline: super::VkPipelineRef,
            groups: [u32; 3],
            push_constants: Vec<u32>,
            root: Option<crate::root::RootRef>,
            views: [u64; 32],
        },
        CopyBuffer {
            dst: super::VkResource,
            dst_offset: u64,
            src: super::VkResource,
            src_offset: u64,
            len: u64,
        },
        CopyMemory {
            dst: u64,
            src: u64,
            len: u64,
        },
    }
    impl Default for VkListState {
        fn default() -> Self {
            Self {
                pipeline: std::ptr::null(),
                commands: Vec::new(),
                topology: 0,
                viewports: Vec::new(),
                scissors: Vec::new(),
                render_targets: [0; 8],
                depth_target: 0,
                vertex_buffers: [None; 16],
                index_buffer: None,
                graphics_views: [0; 32],
                compute_views: [0; 32],
                graphics_constants: [[0; 64]; 32],
                compute_constants: [[0; 64]; 32],
                graphics_root: None,
                compute_root: None,
                graphics_root_args_set: false,
                compute_root_args_set: false,
                descriptor_heaps_set: false,
            }
        }
    }
    impl VkListState {
        pub(super) fn for_pipeline(pipeline: This) -> Self {
            Self {
                pipeline,
                graphics_root: crate::pipeline::root_signature(pipeline),
                compute_root: crate::pipeline::root_signature(pipeline),
                ..Default::default()
            }
        }
    }
    pub(super) fn with_vk(this: This, f: impl FnOnce(&mut VkListState)) {
        if this.is_null() {
            return;
        }
        let state = unsafe { &(*this.cast::<List>()).vk_state };
        f(&mut state.lock().unwrap_or_else(|e| e.into_inner()));
    }
    pub(super) fn take_commands(this: This) -> Vec<VkCommand> {
        if this.is_null() {
            return Vec::new();
        }
        let state = unsafe { &(*this.cast::<List>()).vk_state };
        std::mem::take(&mut state.lock().unwrap_or_else(|e| e.into_inner()).commands)
    }
    pub(super) fn set_pipeline(this: This, pipeline: This) {
        with_vk(this, |state| {
            state.pipeline = pipeline;
            state.graphics_root = crate::pipeline::root_signature(pipeline);
            state.compute_root = crate::pipeline::root_signature(pipeline);
        });
    }
    pub(super) fn barrier(this: This) {
        with_vk(this, |state| state.commands.push(VkCommand::Barrier));
    }
    fn record_draw(
        state: &mut VkListState,
        count: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
        base_vertex: i32,
        index_buffer: Option<IndexView>,
    ) {
        let target = state.render_targets[0];
        let Some(record) = crate::descriptor::rtv_record(target) else {
            super::record_skipped_vulkan_draw(
                "missing or invalid render-target descriptor",
                Some(format!("{target:#x}")),
            );
            return;
        };
        if state.pipeline.is_null() {
            super::record_skipped_vulkan_draw("missing graphics pipeline state", None);
            return;
        }
        let index_buffer = match index_buffer {
            Some(view) => {
                let Some((resource, offset)) =
                    crate::resource::buffer_at_address(view.location, u64::from(view.size))
                else {
                    super::record_skipped_vulkan_draw(
                        "unmapped index buffer",
                        Some(format!("{:#x}", view.location)),
                    );
                    return;
                };
                Some(super::VkIndexBuffer {
                    resource: super::VkResource::retain(resource),
                    offset,
                    size: view.size,
                    format: view.format,
                })
            }
            None => None,
        };
        let input_layout = crate::pipeline::vulkan_input_layout(state.pipeline).unwrap_or_default();
        let slots: std::collections::BTreeSet<u32> =
            input_layout.iter().map(|element| element.slot).collect();
        let mut vertex_buffers = Vec::with_capacity(slots.len());
        for slot in slots {
            let Some(view) = state.vertex_buffers.get(slot as usize).copied().flatten() else {
                super::record_skipped_vulkan_draw(
                    "missing required vertex buffer",
                    Some(format!("slot {slot}")),
                );
                return;
            };
            if view.size == 0 || view.stride == 0 {
                super::record_skipped_vulkan_draw(
                    "empty vertex-buffer view",
                    Some(format!("slot {slot}")),
                );
                return;
            }
            let Some((resource, offset)) =
                crate::resource::buffer_at_address(view.location, u64::from(view.size))
            else {
                super::record_skipped_vulkan_draw(
                    "unmapped vertex buffer",
                    Some(format!("slot {slot}, address {:#x}", view.location)),
                );
                return;
            };
            vertex_buffers.push(super::VkVertexBuffer {
                resource: super::VkResource::retain(resource),
                slot,
                address: view.location,
                offset,
                size: view.size,
                stride: view.stride,
            });
        }
        let push_constants = match crate::root::pack_vulkan_constants(
            state.graphics_root.as_ref(),
            &state.graphics_constants,
        ) {
            Ok(constants) => constants,
            Err(error) => {
                super::record_skipped_vulkan_draw(
                    "graphics root-constant packing failed",
                    Some(format!("{error:#}")),
                );
                return;
            }
        };
        state.commands.push(VkCommand::Draw {
            target: super::VkResource::retain(record.resource),
            pipeline: super::VkPipelineRef::retain(state.pipeline),
            count,
            instances,
            first,
            first_instance,
            base_vertex,
            index_buffer,
            vertex_buffers,
            push_constants,
            topology: state.topology,
            viewport: state.viewports.first().copied(),
            scissor: state.scissors.first().copied(),
            root: state.graphics_root.clone(),
            views: state.graphics_views,
        });
    }
    pub(super) fn clear_color(
        this: This,
        resource: This,
        color: [f32; 4],
        rects: &[(i32, i32, i32, i32)],
    ) {
        if this.is_null() || resource.is_null() {
            return;
        }
        with_vk(this, |state| {
            state.commands.push(VkCommand::ClearColor {
                resource: super::VkResource::retain(resource),
                color,
                rects: rects.to_vec(),
            });
        });
    }
    pub(super) fn clear_depth(
        this: This,
        resource: This,
        flags: u32,
        depth: f32,
        stencil: u32,
        rects: &[(i32, i32, i32, i32)],
    ) {
        if this.is_null() || resource.is_null() {
            return;
        }
        with_vk(this, |state| {
            state.commands.push(VkCommand::ClearDepth {
                resource: super::VkResource::retain(resource),
                flags,
                depth,
                stencil,
                rects: rects.to_vec(),
            });
        });
    }
    pub(super) fn copy_buffer(
        this: This,
        dst: This,
        dst_offset: u64,
        src: This,
        src_offset: u64,
        len: u64,
    ) {
        if this.is_null() || len == 0 {
            return;
        }
        let valid_range = |resource: This, offset: u64| {
            crate::resource::buffer_bytes(resource)
                .is_some_and(|(_, size)| offset.checked_add(len).is_some_and(|end| end <= size))
        };
        if !valid_range(dst, dst_offset) || !valid_range(src, src_offset) {
            tracing::warn!(
                dst_offset,
                src_offset,
                len,
                "invalid D3D12 buffer copy range"
            );
            return;
        }
        with_vk(this, |state| {
            state.commands.push(VkCommand::CopyBuffer {
                dst: super::VkResource::retain(dst),
                dst_offset,
                src: super::VkResource::retain(src),
                src_offset,
                len,
            });
        });
    }
    pub(super) fn copy_memory(this: This, dst: u64, src: u64, len: u64) {
        if this.is_null() || len == 0 {
            return;
        }
        static REPORTED: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(0);
        if REPORTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
            tracing::info!(
                dst = format_args!("{dst:#x}"),
                src = format_args!("{src:#x}"),
                len,
                frame = crate::queue::upcoming_frame(),
                "recorded GDK CopyMemoryToMemoryX"
            );
        }
        with_vk(this, |state| {
            state.commands.push(VkCommand::CopyMemory { dst, src, len });
        });
    }
    fn items<'a, T>(items: *const T, count: u32) -> &'a [T] {
        if items.is_null() || count == 0 {
            return &[];
        }
        unsafe { std::slice::from_raw_parts(items, count as usize) }
    }
    pub(super) extern "win64" fn topology(this: This, t: u32) {
        with_vk(this, |s| s.topology = t);
    }
    pub(super) extern "win64" fn viewports(this: This, count: u32, vps: *const VkViewport) {
        with_vk(this, |s| s.viewports = items(vps, count).to_vec());
    }
    pub(super) extern "win64" fn scissors(this: This, count: u32, rs: *const Rect) {
        with_vk(this, |s| s.scissors = items(rs, count).to_vec());
    }
    pub(super) extern "win64" fn targets(
        this: This,
        count: u32,
        handles: *const u64,
        one_range: u32,
        depth: *const u64,
    ) {
        with_vk(this, |s| {
            s.render_targets = [0; 8];
            let n = (count as usize).min(8);
            if !handles.is_null() && n > 0 {
                if one_range != 0 {
                    let base = unsafe { *handles };
                    for i in 0..n {
                        s.render_targets[i] = base + (i as u64) * 128;
                    }
                } else {
                    for (i, &h) in items(handles, n as u32).iter().enumerate() {
                        s.render_targets[i] = h;
                    }
                }
            }
            s.depth_target = if depth.is_null() {
                0
            } else {
                unsafe { *depth }
            };
        });
    }
    pub(super) extern "win64" fn vertex_buffers(
        this: This,
        start: u32,
        count: u32,
        views: *const VertexView,
    ) {
        with_vk(this, |s| {
            let n = (count as usize).min(16usize.saturating_sub(start as usize));
            if views.is_null() {
                for i in 0..n {
                    s.vertex_buffers[start as usize + i] = None;
                }
            } else {
                for (i, &v) in items(views, n as u32).iter().enumerate() {
                    s.vertex_buffers[start as usize + i] = Some(v);
                }
            }
        });
    }
    pub(super) extern "win64" fn index_buffer(this: This, view: *const IndexView) {
        with_vk(this, |s| s.index_buffer = unsafe { view.as_ref().copied() });
    }
    pub(super) extern "win64" fn graphics_view(this: This, slot: u32, addr: u64) {
        with_vk(this, |s| {
            s.graphics_root_args_set = true;
            if (slot as usize) < 32 {
                s.graphics_views[slot as usize] = addr;
            }
        });
    }
    pub(super) extern "win64" fn compute_view(this: This, slot: u32, addr: u64) {
        with_vk(this, |s| {
            s.compute_root_args_set = true;
            if (slot as usize) < 32 {
                s.compute_views[slot as usize] = addr;
            }
        });
    }
    pub(super) extern "win64" fn graphics_root_signature(this: This, root: This) {
        with_vk(this, |s| {
            s.graphics_root = crate::root::RootRef::retain(root);
            s.graphics_constants = [[0; 64]; 32];
            s.graphics_root_args_set = false;
        });
    }
    pub(super) extern "win64" fn compute_root_signature(this: This, root: This) {
        with_vk(this, |s| {
            s.compute_root = crate::root::RootRef::retain(root);
            s.compute_constants = [[0; 64]; 32];
            s.compute_root_args_set = false;
        });
    }
    pub(super) extern "win64" fn graphics_constant(this: This, slot: u32, val: u32, off: u32) {
        with_vk(this, |s| {
            if let Some(value) = s.graphics_constants.get_mut(slot as usize)
                && let Some(value) = value.get_mut(off as usize)
            {
                *value = val;
            }
        });
    }
    pub(super) extern "win64" fn compute_constant(this: This, slot: u32, val: u32, off: u32) {
        with_vk(this, |s| {
            if let Some(value) = s.compute_constants.get_mut(slot as usize)
                && let Some(value) = value.get_mut(off as usize)
            {
                *value = val;
            }
        });
    }
    pub(super) extern "win64" fn graphics_constants(
        this: This,
        slot: u32,
        count: u32,
        vals: *const u32,
        off: u32,
    ) {
        with_vk(this, |s| {
            let Some(values) = s.graphics_constants.get_mut(slot as usize) else {
                return;
            };
            for (i, &v) in items(vals, count).iter().enumerate() {
                let Some(value) = values.get_mut(off as usize + i) else {
                    break;
                };
                *value = v;
            }
        });
    }
    pub(super) extern "win64" fn compute_constants(
        this: This,
        slot: u32,
        count: u32,
        vals: *const u32,
        off: u32,
    ) {
        with_vk(this, |s| {
            let Some(values) = s.compute_constants.get_mut(slot as usize) else {
                return;
            };
            for (i, &v) in items(vals, count).iter().enumerate() {
                let Some(value) = values.get_mut(off as usize + i) else {
                    break;
                };
                *value = v;
            }
        });
    }
    pub(super) extern "win64" fn draw(
        this: This,
        verts: u32,
        insts: u32,
        first: u32,
        first_inst: u32,
    ) {
        super::count_draw();
        with_vk(this, |s| {
            record_draw(s, verts, insts, first, first_inst, 0, None);
        });
    }
    pub(super) extern "win64" fn draw_indexed(
        this: This,
        idxs: u32,
        insts: u32,
        first: u32,
        base: i32,
        first_inst: u32,
    ) {
        super::count_draw();
        with_vk(this, |s| {
            let index_buffer = s.index_buffer;
            record_draw(s, idxs, insts, first, first_inst, base, index_buffer);
        });
    }
    pub(super) extern "win64" fn dispatch(this: This, x: u32, y: u32, z: u32) {
        super::count_dispatch();
        with_vk(this, |s| {
            if s.pipeline.is_null() || x == 0 || y == 0 || z == 0 {
                return;
            }
            let push_constants = match crate::root::pack_vulkan_constants(
                s.compute_root.as_ref(),
                &s.compute_constants,
            ) {
                Ok(constants) => constants,
                Err(error) => {
                    tracing::error!(%error, "cannot pack D3D12 compute root constants");
                    return;
                }
            };
            s.commands.push(VkCommand::Dispatch {
                pipeline: super::VkPipelineRef::retain(s.pipeline),
                groups: [x, y, z],
                push_constants,
                root: s.compute_root.clone(),
                views: s.compute_views,
            });
        });
    }
    pub(super) extern "win64" fn dispatch_mesh(this: This, x: u32, y: u32, z: u32) {
        super::count_draw();
        if x > 0 && y > 0 && z > 0 {
            super::warn_vulkan_draw();
        }
        let _ = (this, x, y, z);
    }
    pub(super) extern "win64" fn dispatch_mesh_x(this: This, x: u32, _f: u64, _ind: u64, _p: u64) {
        super::count_draw();
        if x > 0 {
            super::warn_vulkan_draw();
        }
        let _ = (this, x);
    }
    pub(super) use super::ignored_state as blend_factor;
    pub(super) extern "win64" fn compute_table(this: This, slot: u32, _handle: u64) {
        with_vk(this, |s| {
            if (slot as usize) < 32 {
                s.compute_root_args_set = true;
                s.compute_views[slot as usize] = _handle;
            }
        });
    }
    pub(super) extern "win64" fn graphics_table(this: This, slot: u32, handle: u64) {
        with_vk(this, |s| {
            if (slot as usize) < 32 {
                s.graphics_root_args_set = true;
                s.graphics_views[slot as usize] = handle;
            }
        });
    }
    pub(super) extern "win64" fn heaps(this: This, count: u32, _heaps: *const This) {
        with_vk(this, |s| s.descriptor_heaps_set = count > 0);
    }
    pub(super) use super::ignored_state as stencil_ref;
    pub(super) use super::ignored_state as depth_bounds;
}

#[cfg(not(windows))]
#[derive(Clone, Copy)]
struct VkCopyPlan {
    src: *mut u8,
    src_size: u64,
    src_offset: u64,
    dst: *mut u8,
    dst_size: u64,
    dst_offset: u64,
    len: u64,
}

#[cfg(not(windows))]
struct VkImportedBuffer {
    buffer: crate::vulkan::memory::HostBuffer,
    writes: Vec<(u64, u64)>,
}

#[cfg(not(windows))]
fn overlapping(src: *mut u8, src_offset: u64, dst: *mut u8, dst_offset: u64, len: u64) -> bool {
    let src_start = (src as usize).saturating_add(src_offset as usize);
    let dst_start = (dst as usize).saturating_add(dst_offset as usize);
    let src_end = src_start.saturating_add(len as usize);
    let dst_end = dst_start.saturating_add(len as usize);
    src_start < dst_end && dst_start < src_end
}

#[cfg(not(windows))]
fn cpu_copy_plans(plans: &[VkCopyPlan]) {
    for plan in plans {
        // SAFETY: the ranges were validated when the D3D12 calls were
        // recorded, and retained resources keep their backing memory alive.
        unsafe {
            std::ptr::copy(
                plan.src.add(plan.src_offset as usize),
                plan.dst.add(plan.dst_offset as usize),
                plan.len as usize,
            );
        }
    }
}

#[cfg(not(windows))]
const UNTRANSLATABLE_GRAPHICS_PIPELINE: &str =
    "pipeline does not have translatable VS and PS";

#[cfg(not(windows))]
fn is_untranslatable_graphics_pipeline(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.to_string() == UNTRANSLATABLE_GRAPHICS_PIPELINE)
}

#[cfg(not(windows))]
fn is_non_fatal_vk_command_error(error: &anyhow::Error) -> bool {
    is_untranslatable_graphics_pipeline(error)
        || error.chain().any(|cause| {
            let message = cause.to_string().to_ascii_lowercase();
            message.contains("translatable compute shader")
                || message.contains("descriptor")
                || message.contains("root slot")
                || message.contains("root signature")
                || message.contains("root-signature")
                || message.contains("root constant")
                || message.contains("unsupported d3d12")
                || message.contains("unmapped d3d12 buffer address")
        })
}

#[cfg(not(windows))]
const MAX_SKIPPED_VK_COMMAND_WARNINGS: usize = 32;

#[cfg(not(windows))]
fn remember_skipped_vk_command(
    warned: &mut std::collections::HashSet<(String, String)>,
    command: &str,
    message: &str,
) -> bool {
    let key = (command.to_owned(), message.to_owned());
    if warned.contains(&key) || warned.len() >= MAX_SKIPPED_VK_COMMAND_WARNINGS {
        return false;
    }
    warned.insert(key)
}

#[cfg(not(windows))]
fn warn_skipped_vk_command(command: &'static str, error: &anyhow::Error) {
    static WARNED: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<(String, String)>>,
    > = std::sync::OnceLock::new();
    let message = error.to_string();
    let should_log = {
        let mut warned = WARNED
            .get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        remember_skipped_vk_command(&mut warned, command, &message)
    };
    if should_log {
        tracing::warn!(
            command,
            error = %message,
            "skipping Vulkan command after a non-fatal translation or binding error"
        )
    }
}

#[cfg(not(windows))]
fn run_vk_copy_plans(plans: &[VkCopyPlan]) -> anyhow::Result<bool> {
    use anyhow::Context;
    use ash::vk;
    use std::collections::HashMap;

    if plans.is_empty() {
        return Ok(false);
    }
    if plans.iter().any(|plan| {
        plan.src_offset % 4 != 0
            || plan.dst_offset % 4 != 0
            || plan.len % 4 != 0
            || overlapping(
                plan.src,
                plan.src_offset,
                plan.dst,
                plan.dst_offset,
                plan.len,
            )
    }) {
        cpu_copy_plans(plans);
        return Ok(false);
    }

    let Ok(vk) = crate::vulkan::context() else {
        tracing::warn!("Vulkan device unavailable; executing recorded buffer copies on the CPU");
        cpu_copy_plans(plans);
        return Ok(false);
    };

    struct Use {
        ptr: *mut u8,
        size: u64,
        usage: vk::BufferUsageFlags,
        writes: Vec<(u64, u64)>,
    }
    let mut uses: HashMap<usize, Use> = HashMap::new();
    for plan in plans {
        let src = uses.entry(plan.src as usize).or_insert_with(|| Use {
            ptr: plan.src,
            size: plan.src_size,
            usage: vk::BufferUsageFlags::empty(),
            writes: Vec::new(),
        });
        src.size = src.size.max(plan.src_size);
        src.usage |= vk::BufferUsageFlags::TRANSFER_SRC;

        let dst = uses.entry(plan.dst as usize).or_insert_with(|| Use {
            ptr: plan.dst,
            size: plan.dst_size,
            usage: vk::BufferUsageFlags::empty(),
            writes: Vec::new(),
        });
        dst.size = dst.size.max(plan.dst_size);
        dst.usage |= vk::BufferUsageFlags::TRANSFER_DST;
        dst.writes.push((plan.dst_offset, plan.len));
    }

    let mut imported = HashMap::with_capacity(uses.len());
    for (key, use_) in uses {
        match vk.import_host_buffer(use_.ptr.cast(), use_.size, use_.usage) {
            Ok(buffer) => {
                imported.insert(
                    key,
                    VkImportedBuffer {
                        buffer,
                        writes: use_.writes,
                    },
                );
            }
            Err(error) => {
                for (_, item) in imported.drain() {
                    vk.destroy_host_buffer(item.buffer);
                }
                tracing::warn!(%error, "Vulkan buffer import failed; executing recorded copies on the CPU");
                cpu_copy_plans(plans);
                return Ok(false);
            }
        }
    }

    let copies: Vec<_> = plans
        .iter()
        .map(|plan| {
            (
                imported[&(plan.src as usize)].buffer.buffer,
                imported[&(plan.dst as usize)].buffer.buffer,
                plan.src_offset,
                plan.dst_offset,
                plan.len,
            )
        })
        .collect();
    if let Err(error) = vk.copy_buffer_regions_sync(&copies) {
        for (_, item) in imported.drain() {
            vk.destroy_host_buffer(item.buffer);
        }
        return Err(error.context("submitting recorded Vulkan buffer copies"));
    }

    let readback_result = imported.values().try_for_each(|item| {
        vk.readback_host_buffer(&item.buffer, &item.writes)
            .context("reading back D3D12 buffer copy results")
    });
    if let Err(error) = readback_result {
        for (_, item) in imported.drain() {
            vk.destroy_host_buffer(item.buffer);
        }
        return Err(error);
    }
    for (_, item) in imported {
        vk.destroy_host_buffer(item.buffer);
    }
    Ok(true)
}

#[cfg(not(windows))]
fn copy_process_memory(dst: u64, src: u64, len: u64) -> anyhow::Result<()> {
    use anyhow::Context;

    anyhow::ensure!(len == 0 || (dst != 0 && src != 0), "null GDK memory-copy address");
    if len == 0 || dst == src {
        return Ok(());
    }

    let dst = usize::try_from(dst).map_err(|_| anyhow::anyhow!("destination address is too large"))?;
    let src = usize::try_from(src).map_err(|_| anyhow::anyhow!("source address is too large"))?;
    let len = usize::try_from(len).map_err(|_| anyhow::anyhow!("copy length is too large"))?;
    let src_end = src
        .checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("source range overflow"))?;
    dst.checked_add(len)
        .ok_or_else(|| anyhow::anyhow!("destination range overflow"))?;
    let backwards = dst > src && dst < src_end;
    let mut scratch = vec![0u8; len.min(64 * 1024)];
    let mut done = 0usize;

    while done < len {
        let chunk = scratch.len().min(len - done);
        let offset = if backwards { len - done - chunk } else { done };
        let source = src
            .checked_add(offset)
            .ok_or_else(|| anyhow::anyhow!("source address overflow"))?;
        let destination = dst
            .checked_add(offset)
            .ok_or_else(|| anyhow::anyhow!("destination address overflow"))?;
        let mut read = 0usize;
        while read < chunk {
            let local = libc::iovec {
                // SAFETY: `read` is within the owned scratch buffer.
                iov_base: unsafe { scratch.as_mut_ptr().add(read) }.cast(),
                iov_len: chunk - read,
            };
            let remote = libc::iovec {
                iov_base: source
                    .checked_add(read)
                    .ok_or_else(|| anyhow::anyhow!("source address overflow"))?
                    as *mut libc::c_void,
                iov_len: chunk - read,
            };
            // SAFETY: process_vm_readv validates the remote range without
            // dereferencing an invalid title address in this process.
            let copied = unsafe {
                libc::process_vm_readv(libc::getpid(), &local, 1, &remote, 1, 0)
            };
            if copied <= 0 {
                return Err(std::io::Error::last_os_error())
                    .context("reading GDK CopyMemoryToMemoryX source");
            }
            read += copied as usize;
        }

        let mut written = 0usize;
        while written < chunk {
            let local = libc::iovec {
                // SAFETY: `written` is within the owned scratch buffer.
                iov_base: unsafe { scratch.as_mut_ptr().add(written) }.cast(),
                iov_len: chunk - written,
            };
            let remote = libc::iovec {
                iov_base: destination
                    .checked_add(written)
                    .ok_or_else(|| anyhow::anyhow!("destination address overflow"))?
                    as *mut libc::c_void,
                iov_len: chunk - written,
            };
            // SAFETY: process_vm_writev validates the remote range and copies
            // from the owned scratch buffer.
            let copied = unsafe {
                libc::process_vm_writev(libc::getpid(), &local, 1, &remote, 1, 0)
            };
            if copied <= 0 {
                return Err(std::io::Error::last_os_error())
                    .context("writing GDK CopyMemoryToMemoryX destination");
            }
            written += copied as usize;
        }
        done += chunk;
    }
    Ok(())
}

/// Takes each list's recorded Vulkan-compatible work and submits it in
/// queue order. `run_one_shot` waits for the Vulkan fence before returning,
/// so a following D3D12 queue signal reflects GPU completion.
#[cfg(not(windows))]
pub(crate) fn execute_vk(lists: &[This]) -> bool {
    let mut plans = Vec::new();
    let mut submitted = false;
    for &this in lists {
        for command in state::take_commands(this) {
            match command {
                state::VkCommand::Barrier => {
                    match run_vk_copy_plans(&plans) {
                        Ok(did_submit) => submitted |= did_submit,
                        Err(error) => {
                            tracing::error!(%error, "recorded Vulkan command-list work failed");
                            return false;
                        }
                    }
                    plans.clear();
                    match run_vk_barrier() {
                        Ok(did_submit) => submitted |= did_submit,
                        Err(error) => {
                            tracing::error!(%error, "recorded Vulkan barrier failed");
                            return false;
                        }
                    }
                }
                state::VkCommand::ClearColor {
                    resource,
                    color,
                    rects,
                } => {
                    if let Err(error) = run_vk_copy_plans(&plans) {
                        tracing::error!(%error, "recorded Vulkan command-list work failed");
                        return false;
                    }
                    plans.clear();
                    match run_vk_clear(resource.0, color, &rects) {
                        Ok(()) => submitted = true,
                        Err(error) => {
                            tracing::error!(%error, "recorded Vulkan render-target clear failed");
                            return false;
                        }
                    }
                }
                state::VkCommand::ClearDepth {
                    resource,
                    flags,
                    depth,
                    stencil,
                    rects,
                } => {
                    if let Err(error) = run_vk_copy_plans(&plans) {
                        tracing::error!(%error, "recorded Vulkan command-list work failed");
                        return false;
                    }
                    plans.clear();
                    match run_vk_clear_depth(resource.0, flags, depth, stencil, &rects) {
                        Ok(()) => submitted = true,
                        Err(error) => {
                            tracing::error!(%error, "recorded Vulkan depth clear failed");
                            return false;
                        }
                    }
                }
                state::VkCommand::Draw {
                    target,
                    pipeline,
                    count,
                    instances,
                    first,
                    first_instance,
                    base_vertex,
                    index_buffer,
                    vertex_buffers,
                    push_constants,
                    topology,
                    viewport,
                    scissor,
                    root,
                    views,
                } => {
                    if let Err(error) = run_vk_copy_plans(&plans) {
                        tracing::error!(%error, "recorded Vulkan command-list work failed");
                        return false;
                    }
                    plans.clear();
                    match run_vk_draw(
                        target.0,
                        pipeline.0,
                        count,
                        instances,
                        first,
                        first_instance,
                        base_vertex,
                        index_buffer,
                        vertex_buffers,
                        push_constants,
                        topology,
                        viewport,
                        scissor,
                        root,
                        views,
                    ) {
                        Ok(()) => {
                            submitted = true;
                            crate::queue::host_drew();
                        }
                        Err(error) if is_non_fatal_vk_command_error(&error) => {
                            record_skipped_vulkan_draw(
                                "Vulkan draw execution failed",
                                Some(format!("{error:#}")),
                            );
                            warn_skipped_vk_command("draw", &error);
                            continue;
                        }
                        Err(error) => {
                            record_skipped_vulkan_draw(
                                "fatal Vulkan draw execution failure",
                                Some(format!("{error:#}")),
                            );
                            tracing::error!(%error, "recorded Vulkan draw failed");
                            return false;
                        }
                    }
                }
                state::VkCommand::Dispatch {
                    pipeline,
                    groups,
                    push_constants,
                    root,
                    views,
                } => {
                    if let Err(error) = run_vk_copy_plans(&plans) {
                        tracing::error!(%error, "recorded Vulkan command-list work failed");
                        return false;
                    }
                    plans.clear();
                    match run_vk_dispatch(pipeline.0, groups, push_constants, root, views) {
                        Ok(()) => {
                            submitted = true;
                            crate::queue::host_dispatched();
                        }
                        Err(error) if is_non_fatal_vk_command_error(&error) => {
                            warn_skipped_vk_command("dispatch", &error);
                            continue;
                        }
                        Err(error) => {
                            tracing::error!(%error, "recorded Vulkan compute dispatch failed");
                            return false;
                        }
                    }
                }
                state::VkCommand::CopyMemory { dst, src, len } => {
                    if let Err(error) = run_vk_copy_plans(&plans) {
                        tracing::error!(%error, "recorded Vulkan command-list work failed");
                        return false;
                    }
                    plans.clear();
                    if crate::queue::upcoming_frame() == 16 {
                        tracing::info!(
                            dst = format_args!("{dst:#x}"),
                            src = format_args!("{src:#x}"),
                            len,
                            "executing GDK CopyMemoryToMemoryX"
                        );
                    }
                    if let Err(error) = copy_process_memory(dst, src, len) {
                        tracing::error!(
                            %error,
                            dst = format_args!("{dst:#x}"),
                            src = format_args!("{src:#x}"),
                            len,
                            "GDK CopyMemoryToMemoryX failed"
                        );
                        return false;
                    }
                }
                state::VkCommand::CopyBuffer {
                    dst,
                    dst_offset,
                    src,
                    src_offset,
                    len,
                } => {
                    let (Some((dst_ptr, dst_size)), Some((src_ptr, src_size))) = (
                        crate::resource::buffer_bytes(dst.0),
                        crate::resource::buffer_bytes(src.0),
                    ) else {
                        tracing::warn!("recorded buffer copy references a non-buffer resource");
                        continue;
                    };
                    if crate::queue::upcoming_frame() == 16 && dst_offset < 96 && len > 0 {
                        let sample_len = len.min(64) as usize;
                        // SAFETY: the copy ranges were validated when recorded.
                        let src_bytes = unsafe {
                            std::slice::from_raw_parts(
                                src_ptr.add(src_offset as usize),
                                sample_len,
                            )
                            .to_vec()
                        };
                        // SAFETY: the copy ranges were validated when recorded.
                        let dst_before = unsafe {
                            std::slice::from_raw_parts(
                                dst_ptr.add(dst_offset as usize),
                                sample_len,
                            )
                            .to_vec()
                        };
                        tracing::info!(
                            src = ?src.0,
                            dst = ?dst.0,
                            src_size,
                            dst_size,
                            src_offset,
                            dst_offset,
                            len,
                            src_bytes = ?src_bytes,
                            dst_before = ?dst_before,
                            "Frame-16 copy involving a 96-byte buffer"
                        );
                    }
                    plans.push(VkCopyPlan {
                        src: src_ptr,
                        src_size,
                        src_offset,
                        dst: dst_ptr,
                        dst_size,
                        dst_offset,
                        len,
                    });
                }
            }
        }
    }
    match run_vk_copy_plans(&plans) {
        Ok(did_submit) => submitted | did_submit,
        Err(error) => {
            tracing::error!(%error, "recorded Vulkan command-list work failed");
            false
        }
    }
}

#[cfg(not(windows))]
struct TemporaryVkBindings {
    context: &'static crate::vulkan::VulkanContext,
    buffers: Vec<(crate::vulkan::memory::HostBuffer, bool)>,
    samplers: Vec<ash::vk::Sampler>,
    default_sampler: Option<ash::vk::Sampler>,
    zero_buffer_storage: Vec<Box<[u8]>>,
    fallback_images: Vec<(
        victory_shader::emit::spirv::SpirvDescriptorKind,
        crate::vulkan::image::VulkanImage,
    )>,
    _resources: Vec<VkResource>,
}

#[cfg(not(windows))]
impl TemporaryVkBindings {
    fn new(context: &'static crate::vulkan::VulkanContext) -> Self {
        Self {
            context,
            buffers: Vec::new(),
            samplers: Vec::new(),
            default_sampler: None,
            zero_buffer_storage: Vec::new(),
            fallback_images: Vec::new(),
            _resources: Vec::new(),
        }
    }

    fn fallback_value(
        &mut self,
        kind: victory_shader::emit::spirv::SpirvDescriptorKind,
    ) -> anyhow::Result<crate::vulkan::shader::DescriptorValue> {
        use victory_shader::emit::spirv::SpirvDescriptorKind as Kind;

        match kind {
            Kind::UniformBuffer | Kind::StorageBuffer => {
                let mut storage = vec![0u8; 256].into_boxed_slice();
                let buffer = self.context.import_host_buffer(
                    storage.as_mut_ptr().cast(),
                    storage.len() as u64,
                    ash::vk::BufferUsageFlags::UNIFORM_BUFFER
                        | ash::vk::BufferUsageFlags::STORAGE_BUFFER,
                )?;
                let value = crate::vulkan::shader::DescriptorValue::Buffer(
                    ash::vk::DescriptorBufferInfo::default()
                        .buffer(buffer.buffer)
                        .offset(0)
                        .range(buffer.size),
                );
                self.zero_buffer_storage.push(storage);
                self.buffers.push((buffer, false));
                Ok(value)
            }
            Kind::SampledImage2d
            | Kind::SampledImage3d
            | Kind::SampledImageCube
            | Kind::SampledImage2dArray
            | Kind::StorageImage1d
            | Kind::StorageImage2d
            | Kind::StorageImage3d
            | Kind::StorageImage1dArray
            | Kind::StorageImage2dArray => {
                let mut index = self
                    .fallback_images
                    .iter()
                    .position(|(cached_kind, _)| *cached_kind == kind);
                if index.is_none() {
                    use ash::vk::{ImageCreateFlags, ImageType, ImageViewType};
                    let (image_type, view_type, depth, layers, flags) = match kind {
                        Kind::SampledImage2d | Kind::StorageImage2d => (
                            ImageType::TYPE_2D,
                            ImageViewType::TYPE_2D,
                            1,
                            1,
                            ImageCreateFlags::empty(),
                        ),
                        Kind::SampledImage3d | Kind::StorageImage3d => (
                            ImageType::TYPE_3D,
                            ImageViewType::TYPE_3D,
                            1,
                            1,
                            ImageCreateFlags::empty(),
                        ),
                        Kind::SampledImageCube => (
                            ImageType::TYPE_2D,
                            ImageViewType::CUBE,
                            1,
                            6,
                            ImageCreateFlags::CUBE_COMPATIBLE,
                        ),
                        Kind::SampledImage2dArray | Kind::StorageImage2dArray => (
                            ImageType::TYPE_2D,
                            ImageViewType::TYPE_2D_ARRAY,
                            1,
                            1,
                            ImageCreateFlags::empty(),
                        ),
                        Kind::StorageImage1d => (
                            ImageType::TYPE_1D,
                            ImageViewType::TYPE_1D,
                            1,
                            1,
                            ImageCreateFlags::empty(),
                        ),
                        Kind::StorageImage1dArray => (
                            ImageType::TYPE_1D,
                            ImageViewType::TYPE_1D_ARRAY,
                            1,
                            1,
                            ImageCreateFlags::empty(),
                        ),
                        _ => unreachable!("image fallback kind was matched above"),
                    };
                    let mut image = crate::vulkan::image::VulkanImage::new_texture_with_flags(
                        self.context,
                        1,
                        1,
                        depth,
                        layers,
                        image_type,
                        view_type,
                        ash::vk::Format::R8G8B8A8_UNORM,
                        flags,
                    )?;
                    if let Err(error) = image.clear_zero(self.context) {
                        image.destroy(self.context);
                        return Err(error);
                    }
                    self.fallback_images.push((kind, image));
                    index = Some(self.fallback_images.len() - 1);
                }
                let image = &mut self.fallback_images[index.expect("image fallback cached")].1;
                let layout = if matches!(
                    kind,
                    Kind::StorageImage1d
                        | Kind::StorageImage2d
                        | Kind::StorageImage3d
                        | Kind::StorageImage1dArray
                        | Kind::StorageImage2dArray
                ) {
                    image.prepare_storage(self.context)?;
                    ash::vk::ImageLayout::GENERAL
                } else {
                    image.prepare_sampled(self.context)?;
                    ash::vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
                };
                Ok(crate::vulkan::shader::DescriptorValue::Image(
                    ash::vk::DescriptorImageInfo::default()
                        .image_view(image.view)
                        .image_layout(layout),
                ))
            }
            Kind::Sampler => {
                let sampler = if let Some(sampler) = self.default_sampler {
                    sampler
                } else {
                    let info = ash::vk::SamplerCreateInfo::default()
                        .mag_filter(ash::vk::Filter::LINEAR)
                        .min_filter(ash::vk::Filter::LINEAR)
                        .mipmap_mode(ash::vk::SamplerMipmapMode::LINEAR)
                        .address_mode_u(ash::vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_v(ash::vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .address_mode_w(ash::vk::SamplerAddressMode::CLAMP_TO_EDGE)
                        .min_lod(0.0)
                        .max_lod(0.0)
                        .unnormalized_coordinates(false);
                    let sampler = unsafe { self.context.device.create_sampler(&info, None) }
                        .map_err(|error| anyhow::anyhow!("creating fallback Vulkan sampler: {error}"))?;
                    self.samplers.push(sampler);
                    self.default_sampler = Some(sampler);
                    sampler
                };
                Ok(crate::vulkan::shader::DescriptorValue::Image(
                    ash::vk::DescriptorImageInfo::default().sampler(sampler),
                ))
            }
            _ => anyhow::bail!("no fallback resource for descriptor kind {kind:?}"),
        }
    }

    fn readback(&self) -> anyhow::Result<()> {
        let mut first_error = None;
        for (buffer, writable) in &self.buffers {
            if !writable {
                continue;
            }
            if let Err(error) = self
                .context
                .readback_host_buffer(buffer, &[(0, buffer.size)])
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

#[cfg(not(windows))]
impl Drop for TemporaryVkBindings {
    fn drop(&mut self) {
        for (_, image) in self.fallback_images.drain(..) {
            image.destroy(self.context);
        }
        for sampler in self.samplers.drain(..) {
            unsafe { self.context.device.destroy_sampler(sampler, None) };
        }
        for (buffer, _) in self.buffers.drain(..) {
            self.context.destroy_host_buffer(buffer);
        }
    }
}

#[cfg(not(windows))]
enum VkTableBinding {
    View(crate::descriptor::View),
    Fallback(crate::vulkan::shader::DescriptorValue),
}

#[cfg(not(windows))]
fn resolve_vk_table_binding(
    handle: u64,
    kind: victory_shader::emit::spirv::SpirvDescriptorKind,
    temporary: &mut TemporaryVkBindings,
) -> anyhow::Result<VkTableBinding> {
    match crate::descriptor::view(handle) {
        Some(view) => Ok(VkTableBinding::View(view)),
        None => Ok(VkTableBinding::Fallback(
            temporary.fallback_value(kind)?,
        )),
    }
}

#[cfg(not(windows))]
fn resolve_vk_image_binding(
    view: Option<&crate::descriptor::View>,
    kind: victory_shader::emit::spirv::SpirvDescriptorKind,
    temporary: &mut TemporaryVkBindings,
) -> anyhow::Result<(ash::vk::DescriptorImageInfo, Option<This>)> {
    use victory_shader::emit::spirv::SpirvDescriptorKind as Kind;

    let resource = match view {
        Some(crate::descriptor::View::Shader(resource, _)) if *resource != 0 => {
            Some(*resource as This)
        }
        Some(crate::descriptor::View::Unordered(resource, _, _)) if *resource != 0 => {
            Some(*resource as This)
        }
        _ => None,
    };
    if let Some(resource) = resource
        && let Some(image) = crate::resource::with_vulkan_image(resource, |image, context| {
            let layout = if matches!(
                kind,
                Kind::SampledImage2d
                    | Kind::SampledImage3d
                    | Kind::SampledImageCube
                    | Kind::SampledImage2dArray
            ) {
                image.prepare_sampled(context)?;
                ash::vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
            } else {
                image.prepare_storage(context)?;
                ash::vk::ImageLayout::GENERAL
            };
            Ok(ash::vk::DescriptorImageInfo::default()
                .image_view(image.view)
                .image_layout(layout))
        })?
    {
        temporary._resources.push(VkResource::retain(resource));
        return Ok((image, Some(resource)));
    }
    match temporary.fallback_value(kind)? {
        crate::vulkan::shader::DescriptorValue::Image(image) => Ok((image, None)),
        _ => anyhow::bail!("null image descriptor resolved to a non-image fallback"),
    }
}

#[cfg(not(windows))]
fn vulkan_primitive_topology(topology: u32) -> Option<ash::vk::PrimitiveTopology> {
    use ash::vk::PrimitiveTopology as VkTopology;

    Some(match topology {
        0 | 4 | 17 | 19 | 32 => VkTopology::TRIANGLE_LIST,
        1 => VkTopology::POINT_LIST,
        2 => VkTopology::LINE_LIST,
        3 | 18 => VkTopology::LINE_STRIP,
        5 | 20 => VkTopology::TRIANGLE_STRIP,
        6 => VkTopology::TRIANGLE_FAN,
        10 => VkTopology::LINE_LIST_WITH_ADJACENCY,
        11 => VkTopology::LINE_STRIP_WITH_ADJACENCY,
        12 => VkTopology::TRIANGLE_LIST_WITH_ADJACENCY,
        13 => VkTopology::TRIANGLE_STRIP_WITH_ADJACENCY,
        33..=64 => VkTopology::PATCH_LIST,
        _ => return None,
    })
}

#[cfg(not(windows))]
fn spirv_output_stores(words: &[u32], decoration: u32) -> Vec<(u32, Option<[u32; 4]>)> {
    let mut locations = std::collections::HashMap::new();
    let mut outputs = std::collections::HashSet::new();
    let mut constants = std::collections::HashMap::new();
    let mut vectors = std::collections::HashMap::new();
    let mut stores = Vec::new();
    let mut at = 5;
    while at < words.len() {
        let header = words[at];
        let count = (header >> 16) as usize;
        if count == 0 || at + count > words.len() {
            break;
        }
        let operands = &words[at + 1..at + count];
        match (header as u16, operands) {
            (71, [id, kind, value, ..]) if *kind == decoration => {
                locations.insert(*id, *value);
            }
            (59, [_, id, 3, ..]) => {
                outputs.insert(*id);
            }
            (43, [_, id, value, ..]) => {
                constants.insert(*id, *value);
            }
            (124, [_, id, source, ..]) => {
                if let Some(value) = constants.get(source).copied() {
                    constants.insert(*id, value);
                }
            }
            (80, [_, id, components @ ..]) => {
                if components.len() == 4 {
                    let value = components
                        .iter()
                        .map(|component| constants.get(component).copied())
                        .collect::<Option<Vec<_>>>()
                        .and_then(|values| values.try_into().ok());
                    if let Some(value) = value {
                        vectors.insert(*id, value);
                    }
                }
            }
            (62, [pointer, value, ..]) if outputs.contains(pointer) => {
                if let Some(&location) = locations.get(pointer) {
                    stores.push((location, vectors.get(value).copied()));
                }
            }
            _ => {}
        }
        at += count;
    }
    stores.sort_by_key(|(location, _)| *location);
    stores
}

#[cfg(not(windows))]
fn run_vk_draw(
    target: This,
    pipeline: This,
    count: u32,
    instances: u32,
    first: u32,
    first_instance: u32,
    base_vertex: i32,
    index_buffer: Option<VkIndexBuffer>,
    vertex_buffers: Vec<VkVertexBuffer>,
    push_constants: Vec<u32>,
    topology: u32,
    viewport: Option<state::VkViewport>,
    scissor: Option<Rect>,
    root: Option<crate::root::RootRef>,
    root_views: [u64; 32],
) -> anyhow::Result<()> {
    anyhow::ensure!(count > 0 && instances > 0, "empty D3D12 draw");
    let frame = crate::queue::upcoming_frame();
    let diagnose = frame == 16;
    let shader_hashes = diagnose
        .then(|| crate::pipeline::vulkan_shader_hashes(pipeline))
        .flatten();
    let shader_metadata = diagnose
        .then(|| crate::pipeline::vulkan_shader_metadata(pipeline))
        .flatten();
    let viewport_values =
        viewport.map(|v| (v.x, v.y, v.width, v.height, v.min_depth, v.max_depth));
    let scissor_values = scissor.map(|r| (r.left, r.top, r.right, r.bottom));
    let topology_value = topology;
    let indexed = index_buffer.is_some();
    let (vertex, pixel) = crate::pipeline::vulkan_shaders(pipeline)
        .ok_or_else(|| anyhow::anyhow!(UNTRANSLATABLE_GRAPHICS_PIPELINE))?;
    let vertex_fallbacks = vertex.fallback_instructions.clone();
    let pixel_fallbacks = pixel.fallback_instructions.clone();
    let descriptors: Vec<_> = vertex
        .descriptors
        .iter()
        .chain(&pixel.descriptors)
        .copied()
        .collect();
    let context = crate::vulkan::context()?;
    let root_info = root
        .as_ref()
        .map(|root| crate::root::vulkan_info(root.this()))
        .transpose()?;
    let mut temporary = TemporaryVkBindings::new(context);
    let mut descriptor_values = Vec::with_capacity(descriptors.len());
    let mut descriptor_binding_diagnostics = Vec::new();
    use victory_shader::emit::spirv::SpirvDescriptorKind as Kind;
    for descriptor in &descriptors {
        if descriptor.static_sampler {
            descriptor_values.push(temporary.fallback_value(Kind::Sampler)?);
            continue;
        }
        let slot = descriptor.set as usize;
        anyhow::ensure!(
            slot < root_views.len(),
            "root slot {slot} exceeds D3D12 limit"
        );
        let root_parameter = root_info
            .as_ref()
            .and_then(|info| info.parameters.get(slot))
            .ok_or_else(|| {
                anyhow::anyhow!("shader descriptor refers to missing root slot {slot}")
            })?;
        let is_table = matches!(
            &root_parameter.kind,
            crate::root::VulkanRootParameterKind::Table(_)
        );
        let handle = if is_table {
            let base = root_views[slot];
            anyhow::ensure!(base != 0, "root descriptor table {slot} was not set");
            let stride =
                if descriptor.kind == victory_shader::emit::spirv::SpirvDescriptorKind::Sampler {
                    16
                } else {
                    32
                };
            base.checked_add(u64::from(descriptor.binding) * stride)
                .ok_or_else(|| anyhow::anyhow!("root descriptor handle overflow"))?
        } else {
            root_views[slot]
        };
        let view = match if is_table {
            Some(resolve_vk_table_binding(
                handle,
                descriptor.kind,
                &mut temporary,
            )?)
        } else {
            None
        } {
            Some(VkTableBinding::View(view)) => Some(view),
            Some(VkTableBinding::Fallback(value)) => {
                descriptor_values.push(value);
                continue;
            }
            None => None,
        };
        match descriptor.kind {
            Kind::UniformBuffer | Kind::StorageBuffer => {
                let Some((resource, pointer, size, writable)) =
                    resolve_vulkan_buffer_binding(view, handle, root_parameter, descriptor.kind)?
                else {
                    descriptor_values.push(temporary.fallback_value(descriptor.kind)?);
                    continue;
                };
                if !resource.is_null() {
                    temporary._resources.push(VkResource::retain(resource));
                }
                if diagnose {
                    let sample_len = size.min(64) as usize;
                    let first_bytes = (sample_len > 0)
                        .then(|| unsafe { std::slice::from_raw_parts(pointer, sample_len).to_vec() });
                    descriptor_binding_diagnostics.push(format!(
                        "buffer set={} binding={} kind={:?} handle={handle:#x} resource={resource:p} pointer={pointer:p} size={size} first_bytes={first_bytes:?}",
                        descriptor.set, descriptor.binding, descriptor.kind
                    ));
                }
                let buffer = context.import_host_buffer(
                    pointer.cast(),
                    size,
                    ash::vk::BufferUsageFlags::UNIFORM_BUFFER
                        | ash::vk::BufferUsageFlags::STORAGE_BUFFER,
                )?;
                descriptor_values.push(crate::vulkan::shader::DescriptorValue::Buffer(
                    ash::vk::DescriptorBufferInfo::default()
                        .buffer(buffer.buffer)
                        .offset(0)
                        .range(size),
                ));
                temporary.buffers.push((buffer, writable));
            }
            Kind::SampledImage2d
            | Kind::SampledImage3d
            | Kind::SampledImageCube
            | Kind::SampledImage2dArray
            | Kind::StorageImage1d
            | Kind::StorageImage2d
            | Kind::StorageImage3d
            | Kind::StorageImage1dArray
            | Kind::StorageImage2dArray => {
                let (image_info, _) =
                    resolve_vk_image_binding(view.as_ref(), descriptor.kind, &mut temporary)?;
                descriptor_values.push(crate::vulkan::shader::DescriptorValue::Image(image_info));
            }
            Kind::Sampler => {
                let description = match view {
                    Some(crate::descriptor::View::Sampler(description)) => description,
                    None if is_table => {
                        descriptor_values.push(temporary.fallback_value(descriptor.kind)?);
                        continue;
                    }
                    _ => anyhow::bail!("sampler descriptor is missing a D3D12 sampler"),
                };
                let sampler = context.create_d3d12_sampler(description)?;
                temporary.samplers.push(sampler);
                descriptor_values.push(crate::vulkan::shader::DescriptorValue::Image(
                    ash::vk::DescriptorImageInfo::default().sampler(sampler),
                ));
            }
        }
    }
    let input_layout = crate::pipeline::vulkan_input_layout(pipeline)
        .ok_or_else(|| anyhow::anyhow!("pipeline has no Vulkan input-layout metadata"))?;
    let viewport = viewport.map(|v| ash::vk::Viewport {
        x: v.x,
        y: v.y,
        width: v.width,
        height: v.height,
        min_depth: v.min_depth,
        max_depth: v.max_depth,
    });
    let topology = vulkan_primitive_topology(topology)
        .ok_or_else(|| anyhow::anyhow!("unsupported D3D12 primitive topology {topology}"))?;
    let mut draw_scissor = None;
    let mut vertex_buffer_diagnostics = Vec::new();
    let rendered = crate::resource::with_vulkan_image(target, |image, context| {
        if let Some(rect) = scissor {
            let x0 = rect.left.clamp(0, image.width as i32);
            let y0 = rect.top.clamp(0, image.height as i32);
            let x1 = rect.right.clamp(0, image.width as i32);
            let y1 = rect.bottom.clamp(0, image.height as i32);
            if x1 <= x0 || y1 <= y0 {
                return Ok(());
            }

            draw_scissor = Some(ash::vk::Rect2D {
                offset: ash::vk::Offset2D { x: x0, y: y0 },
                extent: ash::vk::Extent2D {
                    width: (x1 - x0) as u32,
                    height: (y1 - y0) as u32,
                },
            });
        }
        let index = index_buffer
            .map(|view| {
                let kind = match view.format {
                    57 => ash::vk::IndexType::UINT16,
                    42 => ash::vk::IndexType::UINT32,
                    format => anyhow::bail!("unsupported D3D12 index format {format}"),
                };
                let (base, size) = crate::resource::buffer_bytes(view.resource.0)
                    .ok_or_else(|| anyhow::anyhow!("index buffer resource was released"))?;
                let end = view
                    .offset
                    .checked_add(u64::from(view.size))
                    .ok_or_else(|| anyhow::anyhow!("index buffer range overflow"))?;
                anyhow::ensure!(end <= size, "index buffer view exceeds its resource");
                let ptr = unsafe { base.add(view.offset as usize) }.cast::<std::ffi::c_void>();
                Ok((ptr, u64::from(view.size), kind))
            })
            .transpose()?;
        let mut vertex_views = Vec::with_capacity(vertex_buffers.len());
        for view in &vertex_buffers {
            let (base, size) = crate::resource::buffer_bytes(view.resource.0)
                .ok_or_else(|| anyhow::anyhow!("vertex buffer resource was released"))?;
            let end = view
                .offset
                .checked_add(u64::from(view.size))
                .ok_or_else(|| anyhow::anyhow!("vertex buffer range overflow"))?;
            anyhow::ensure!(end <= size, "vertex buffer view exceeds its resource");
            let ptr = unsafe { base.add(view.offset as usize) }.cast::<std::ffi::c_void>();
            vertex_views.push((view.slot, ptr, u64::from(view.size), view.stride));
            if diagnose {
                let byte_count = usize::try_from(u64::from(view.size).min(16)).unwrap_or(0);
                let mut first_bytes = vec![0; byte_count];
                // SAFETY: the resource mapping and view range were checked above.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        ptr.cast::<u8>(),
                        first_bytes.as_mut_ptr(),
                        byte_count,
                    );
                }
                vertex_buffer_diagnostics.push((
                    view.slot,
                    view.address,
                    view.stride,
                    first_bytes,
                ));
            }
        }
        image.draw_spirv(
            context,
            &vertex.words,
            &pixel.words,
            &descriptors,
            &descriptor_values,
            topology,
            count,
            instances,
            first,
            first_instance,
            base_vertex,
            index,
            &vertex_views,
            &input_layout,
            &push_constants,
            viewport,
            draw_scissor,
        )
    })?;
    if rendered.is_some() {
        temporary.readback()?;
        if diagnose {
            let probe = crate::resource::readback_vulkan_texture(target);
            let (nonzero_bytes, any_nonzero, center_pixel, probe_error) = match probe {
                Ok(Some(bytes)) => {
                    let nonzero = bytes.iter().filter(|&&byte| byte != 0).count();
                    let extent = crate::resource::texture_memory(target)
                        .map(|(_, desc)| (desc.width as usize, desc.height as usize));
                    let center: Option<[u8; 4]> = extent.and_then(|(width, height)| {
                        if width == 0 || height == 0 {
                            return None;
                        }
                        let offset = (height / 2 * width + width / 2) * 4;
                        bytes
                            .get(offset..offset + 4)
                            .and_then(|pixel| pixel.try_into().ok())
                    });
                    (Some(nonzero), Some(nonzero > 0), center, None)
                }
                Ok(None) => (None, None, None, None),
                Err(error) => (None, None, None, Some(format!("{error:#}"))),
            };
            let rt_extent = crate::resource::texture_memory(target)
                .map(|(_, desc)| (desc.width, desc.height));
            let rt_format = crate::resource::texture_formats(target);
            let vk_dynamic_viewport = viewport_values.unwrap_or_else(|| {
                let (width, height) = rt_extent.unwrap_or((0, 0));
                (0.0, 0.0, width as f32, height as f32, 0.0, 1.0)
            });
            let vk_dynamic_scissor = draw_scissor.unwrap_or_else(|| {
                let (width, height) = rt_extent.unwrap_or((0, 0));
                ash::vk::Rect2D {
                    offset: ash::vk::Offset2D { x: 0, y: 0 },
                    extent: ash::vk::Extent2D {
                        width: width.min(u64::from(u32::MAX)) as u32,
                        height,
                    },
                }
            });
            let fragment_output_stores = spirv_output_stores(&pixel.words, 30);
            let vertex_builtin_stores = spirv_output_stores(&vertex.words, 11);
            let vb_addr = vertex_buffer_diagnostics
                .first()
                .map(|(_, address, _, _)| format!("{address:#x}"));
            let vb_first_16 = vertex_buffer_diagnostics
                .first()
                .map(|(_, _, _, bytes)| bytes.as_slice());
            tracing::info!(
                frame,
                vs_hash = ?shader_hashes.as_ref().map(|(vs, _)| vs),
                ps_hash = ?shader_hashes.as_ref().map(|(_, ps)| ps),
                vertex_count = count,
                index_count = indexed.then_some(count),
                instance_count = instances,
                first_vertex = first,
                first_instance,
                base_vertex,
                indexed,
                topology = topology_value,
                vk_topology = ?vulkan_primitive_topology(topology_value),
                vb_addr = ?vb_addr,
                vb_first_16 = ?vb_first_16,
                vertex_buffers = ?vertex_buffer_diagnostics,
                input_layout = ?input_layout,
                rt_ptr = format_args!("{target:p}"),
                rt_extent = ?rt_extent,
                rt_format = ?rt_format,
                viewport = ?viewport_values,
                scissor = ?scissor_values,
                vk_dynamic_viewport = ?vk_dynamic_viewport,
                vk_dynamic_scissor = ?vk_dynamic_scissor,
                vk_cull_mode = "NONE",
                vk_front_face = "CLOCKWISE",
                vk_depth_test_enable = false,
                vk_depth_write_enable = false,
                vk_depth_compare_op = "not_applicable (no depth-stencil state or attachment)",
                vk_blend_enable = false,
                vk_color_write_mask = "RGBA",
                vs_fallback_instructions = ?vertex_fallbacks,
                ps_fallback_instructions = ?pixel_fallbacks,
                shader_metadata = ?shader_metadata,
                descriptor_bindings = ?descriptor_binding_diagnostics,
                bound_root_views = ?root_views
                    .iter()
                    .enumerate()
                    .filter(|(_, view)| **view != 0)
                    .collect::<Vec<_>>(),
                vertex_builtin_stores = ?vertex_builtin_stores,
                fragment_output_stores = ?fragment_output_stores,
                rt_nonzero_bytes = ?nonzero_bytes,
                rt_has_nonzero_bytes = ?any_nonzero,
                rt_center_pixel_rgba = ?center_pixel,
                probe_error = ?probe_error,
                "frame-16 Vulkan draw and target probe"
            );
        }
    }
    anyhow::ensure!(rendered.is_some(), "D3D12 draw target is not a texture");
    crate::resource::note_vulkan_present_target(target);
    Ok(())
}

#[cfg(not(windows))]
fn run_vk_dispatch(
    pipeline: This,
    groups: [u32; 3],
    push_constants: Vec<u32>,
    root: Option<crate::root::RootRef>,
    views: [u64; 32],
) -> anyhow::Result<()> {
    let frame = crate::queue::upcoming_frame();
    let diagnose = frame == 16;
    let shader_hash = diagnose
        .then(|| crate::pipeline::vulkan_compute_shader_hash(pipeline))
        .flatten();
    let shader = crate::pipeline::vulkan_compute_shader(pipeline)
        .ok_or_else(|| anyhow::anyhow!("pipeline does not have a translatable compute shader"))?;
    let context = crate::vulkan::context()?;
    let root_info = root
        .as_ref()
        .map(|root| crate::root::vulkan_info(root.this()))
        .transpose()?;
    let mut temporary = TemporaryVkBindings::new(context);
    let mut image_store_targets = Vec::new();
    let result = (|| {
        use crate::vulkan::shader::DescriptorValue;
        use victory_shader::emit::spirv::SpirvDescriptorKind as Kind;

        let mut descriptor_values = Vec::with_capacity(shader.descriptors.len());
        for descriptor in &shader.descriptors {
            if descriptor.static_sampler {
                descriptor_values.push(temporary.fallback_value(Kind::Sampler)?);
                continue;
            }
            let slot = descriptor.set as usize;
            let root_parameter = root_info
                .as_ref()
                .and_then(|info| info.parameters.get(slot))
                .ok_or_else(|| {
                    anyhow::anyhow!("shader descriptor refers to missing root slot {slot}")
                })?;
            let is_table = matches!(
                &root_parameter.kind,
                crate::root::VulkanRootParameterKind::Table(_)
            );
            let handle = match &root_parameter.kind {
                crate::root::VulkanRootParameterKind::Table(_) => {
                    let base = views[slot];
                    anyhow::ensure!(base != 0, "root descriptor table {slot} was not set");
                    let stride = if descriptor.kind
                        == victory_shader::emit::spirv::SpirvDescriptorKind::Sampler
                    {
                        16
                    } else {
                        32
                    };
                    base.checked_add(u64::from(descriptor.binding) * stride)
                        .ok_or_else(|| anyhow::anyhow!("root descriptor handle overflow"))?
                }
                _ => views[slot],
            };
            let view = match if is_table {
                Some(resolve_vk_table_binding(
                    handle,
                    descriptor.kind,
                    &mut temporary,
                )?)
            } else {
                None
            } {
                Some(VkTableBinding::View(view)) => Some(view),
                Some(VkTableBinding::Fallback(value)) => {
                    descriptor_values.push(value);
                    continue;
                }
                None => None,
            };
            match descriptor.kind {
                Kind::UniformBuffer | Kind::StorageBuffer => {
                    let Some((resource, pointer, size, writable)) = resolve_vulkan_buffer_binding(
                        view,
                        handle,
                        root_parameter,
                        descriptor.kind,
                    )?
                    else {
                        descriptor_values.push(temporary.fallback_value(descriptor.kind)?);
                        continue;
                    };
                    if !resource.is_null() {
                        temporary._resources.push(VkResource::retain(resource));
                    }
                    let buffer = context.import_host_buffer(
                        pointer.cast(),
                        size,
                        ash::vk::BufferUsageFlags::UNIFORM_BUFFER
                            | ash::vk::BufferUsageFlags::STORAGE_BUFFER,
                    )?;
                    descriptor_values.push(DescriptorValue::Buffer(
                        ash::vk::DescriptorBufferInfo::default()
                            .buffer(buffer.buffer)
                            .offset(0)
                            .range(size),
                    ));
                    temporary.buffers.push((buffer, writable));
                }
                Kind::SampledImage2d
                | Kind::SampledImage3d
                | Kind::SampledImageCube
                | Kind::SampledImage2dArray
                | Kind::StorageImage1d
                | Kind::StorageImage2d
                | Kind::StorageImage3d
                | Kind::StorageImage1dArray
                | Kind::StorageImage2dArray => {
                    let (image_info, resource) =
                        resolve_vk_image_binding(view.as_ref(), descriptor.kind, &mut temporary)?;
                    if matches!(
                        descriptor.kind,
                        Kind::StorageImage1d
                            | Kind::StorageImage2d
                            | Kind::StorageImage3d
                            | Kind::StorageImage1dArray
                            | Kind::StorageImage2dArray
                    ) && let Some(resource) = resource
                    {
                        image_store_targets.push(resource);
                    }
                    descriptor_values.push(DescriptorValue::Image(image_info));
                }
                Kind::Sampler => {
                    let description = match view {
                        Some(crate::descriptor::View::Sampler(description)) => description,
                        _ => anyhow::bail!("sampler descriptor is missing a D3D12 sampler"),
                    };
                    let sampler = context.create_d3d12_sampler(description)?;
                    temporary.samplers.push(sampler);
                    descriptor_values.push(DescriptorValue::Image(
                        ash::vk::DescriptorImageInfo::default().sampler(sampler),
                    ));
                }
            }
        }
        context.dispatch_compute_sync_with_descriptor_values(
            &shader.words,
            &shader.descriptors,
            &descriptor_values,
            groups,
            &push_constants,
        )
    })();
    if result.is_ok() {
        let mut probed_targets = Vec::new();
        for resource in image_store_targets {
            if diagnose && probed_targets.contains(&(resource as usize)) {
                continue;
            }
            if diagnose {
                probed_targets.push(resource as usize);
                let probe = crate::resource::readback_vulkan_texture(resource);
                let (nonzero_bytes, any_nonzero, center_pixel, probe_error) = match probe {
                    Ok(Some(bytes)) => {
                        let nonzero = bytes.iter().filter(|&&byte| byte != 0).count();
                        let extent = crate::resource::texture_memory(resource)
                            .map(|(_, desc)| (desc.width as usize, desc.height as usize));
                        let center: Option<[u8; 4]> = extent.and_then(|(width, height)| {
                            if width == 0 || height == 0 {
                                return None;
                            }
                            let offset = (height / 2 * width + width / 2) * 4;
                            bytes
                                .get(offset..offset + 4)
                                .and_then(|pixel| pixel.try_into().ok())
                        });
                        (Some(nonzero), Some(nonzero > 0), center, None)
                    }
                    Ok(None) => (None, None, None, None),
                    Err(error) => (None, None, None, Some(format!("{error:#}"))),
                };
                let uav_extent = crate::resource::texture_memory(resource)
                    .map(|(_, desc)| (desc.width, desc.height));
                let uav_format = crate::resource::texture_formats(resource);
                tracing::info!(
                    frame,
                    cs_hash = ?shader_hash,
                    groups = ?groups,
                    uav_ptr = format_args!("{resource:p}"),
                    uav_extent = ?uav_extent,
                    uav_format = ?uav_format,
                    uav_nonzero_bytes = ?nonzero_bytes,
                    uav_has_nonzero_bytes = ?any_nonzero,
                    uav_center_pixel_rgba = ?center_pixel,
                    probe_error = ?probe_error,
                    "frame-16 compute image-store target probe"
                );
            }
            crate::resource::note_vulkan_present_target(resource);
        }
    }
    let readback_error = temporary.readback().err();
    drop(temporary);
    match (result, readback_error) {
        (Ok(()), Some(error)) => Err(error),
        (Err(error), Some(readback_error)) => {
            tracing::error!(%readback_error, "Vulkan compute buffer readback also failed");
            Err(error)
        }
        (result, None) => result,
    }
}

#[cfg(not(windows))]
fn resolve_vulkan_buffer_address(
    address: u64,
    requested_size: u64,
) -> anyhow::Result<(This, *mut u8, u64)> {
    let (resource, offset) = crate::resource::buffer_at_address(address, 1)
        .ok_or_else(|| anyhow::anyhow!("unmapped D3D12 buffer address {address:#x}"))?;
    let (base, size) = crate::resource::buffer_bytes(resource)
        .ok_or_else(|| anyhow::anyhow!("D3D12 address {address:#x} is not a buffer"))?;
    let available = size
        .checked_sub(offset)
        .ok_or_else(|| anyhow::anyhow!("D3D12 buffer address exceeds its resource"))?;
    let range = bounded_vulkan_buffer_range(
        available,
        requested_size,
        victory_shader::emit::spirv::SpirvDescriptorKind::StorageBuffer,
    )?;
    let offset =
        usize::try_from(offset).map_err(|_| anyhow::anyhow!("D3D12 buffer offset is too large"))?;
    let pointer = unsafe { base.add(offset) };
    Ok((resource, pointer, range))
}

#[cfg(not(windows))]
const MAX_UNIFORM_BUFFER_WINDOW: u64 = 64 * 1024;
#[cfg(not(windows))]
const MAX_STORAGE_BUFFER_WINDOW: u64 = 16 * 1024 * 1024;

#[cfg(not(windows))]
fn bounded_vulkan_buffer_range(
    available: u64,
    requested_size: u64,
    kind: victory_shader::emit::spirv::SpirvDescriptorKind,
) -> anyhow::Result<u64> {
    use victory_shader::emit::spirv::SpirvDescriptorKind as Kind;
    let limit = match kind {
        Kind::UniformBuffer => MAX_UNIFORM_BUFFER_WINDOW,
        _ => MAX_STORAGE_BUFFER_WINDOW,
    };
    let range = if requested_size == 0 {
        available.min(limit)
    } else {
        requested_size
            .min(available)
            .min(if kind == Kind::UniformBuffer {
                MAX_UNIFORM_BUFFER_WINDOW
            } else {
                u64::MAX
            })
    };
    anyhow::ensure!(range > 0, "D3D12 buffer descriptor has an empty range");
    Ok(range)
}

#[cfg(not(windows))]
fn resolve_vulkan_buffer_address_for_kind(
    address: u64,
    requested_size: u64,
    kind: victory_shader::emit::spirv::SpirvDescriptorKind,
) -> anyhow::Result<(This, *mut u8, u64)> {
    let (resource, pointer, size) = resolve_vulkan_buffer_address(address, requested_size)?;
    let size = bounded_vulkan_buffer_range(size, requested_size, kind)?;
    Ok((resource, pointer, size))
}

#[cfg(not(windows))]
fn resolve_vulkan_placed_buffer_address(
    address: u64,
    requested_size: u64,
    kind: victory_shader::emit::spirv::SpirvDescriptorKind,
) -> anyhow::Result<(This, *mut u8, u64)> {
    let limit = match kind {
        victory_shader::emit::spirv::SpirvDescriptorKind::UniformBuffer => {
            MAX_UNIFORM_BUFFER_WINDOW
        }
        _ => MAX_STORAGE_BUFFER_WINDOW,
    };
    if crate::resource::buffer_at_address(address, 1).is_some() {
        let (resource, pointer, size) = resolve_vulkan_buffer_address(address, requested_size)?;
        return Ok((resource, pointer, size.min(limit)));
    }

    let size = if requested_size == 0 {
        limit
    } else {
        requested_size.min(limit)
    };
    anyhow::ensure!(size > 0, "placed buffer descriptor has an empty range");
    let pointer = usize::try_from(address)
        .map_err(|_| anyhow::anyhow!("placed buffer address is too large"))?
        as *mut u8;
    Ok((std::ptr::null_mut(), pointer, size))
}

#[cfg(not(windows))]
fn resolve_vulkan_resource_buffer_view(
    resource: This,
    description: Option<[u32; 10]>,
    kind: victory_shader::emit::spirv::SpirvDescriptorKind,
) -> anyhow::Result<(This, *mut u8, u64)> {
    let (base, available) = crate::resource::buffer_bytes(resource)
        .ok_or_else(|| anyhow::anyhow!("descriptor is not a buffer view"))?;
    let (offset, requested) = match description.filter(|desc| desc[1] == 1) {
        Some(desc) => {
            let first_element = u64::from(desc[2]) | (u64::from(desc[3]) << 32);
            let element_count = u64::from(desc[4]);
            let element_size = u64::from(if desc[5] == 0 { 4 } else { desc[5] });
            let offset = first_element
                .checked_mul(element_size)
                .ok_or_else(|| anyhow::anyhow!("buffer view offset overflow"))?;
            let size = element_count
                .checked_mul(element_size)
                .ok_or_else(|| anyhow::anyhow!("buffer view size overflow"))?;
            (offset, size)
        }
        None => (
            0,
            available.min(match kind {
                victory_shader::emit::spirv::SpirvDescriptorKind::UniformBuffer => {
                    MAX_UNIFORM_BUFFER_WINDOW
                }
                _ => MAX_STORAGE_BUFFER_WINDOW,
            }),
        ),
    };
    anyhow::ensure!(
        offset <= available,
        "buffer view starts beyond its resource"
    );
    let range = requested.min(available - offset);
    anyhow::ensure!(range > 0, "buffer view has an empty range");
    let range = if kind == victory_shader::emit::spirv::SpirvDescriptorKind::UniformBuffer {
        range.min(MAX_UNIFORM_BUFFER_WINDOW)
    } else {
        range
    };
    let offset =
        usize::try_from(offset).map_err(|_| anyhow::anyhow!("buffer view offset is too large"))?;
    let pointer = unsafe { base.add(offset) };
    Ok((resource, pointer, range))
}

#[cfg(not(windows))]
fn resolve_vulkan_buffer_binding(
    view: Option<crate::descriptor::View>,
    handle: u64,
    root_parameter: &crate::root::VulkanRootParameter,
    kind: victory_shader::emit::spirv::SpirvDescriptorKind,
) -> anyhow::Result<Option<(This, *mut u8, u64, bool)>> {
    use crate::descriptor::View;
    use victory_shader::emit::spirv::SpirvDescriptorKind as Kind;

    let writable = kind == Kind::StorageBuffer
        && match view.as_ref() {
            Some(View::Unordered(..)) => true,
            Some(View::Placed(unordered, ..)) => *unordered,
            Some(_) => false,
            None => matches!(
                &root_parameter.kind,
                crate::root::VulkanRootParameterKind::Uav { .. }
            ),
        };
    if let Some(View::Placed(_, resource, desc)) = view.as_ref() {
        let base_address = u64::from(desc[10]) | (u64::from(desc[11]) << 32);
        if base_address == 0 {
            return Ok(None);
        }
        let (byte_offset, byte_size) = if resource[0] == 1 && desc[1] == 1 {
            let first_element = u64::from(desc[2]) | (u64::from(desc[3]) << 32);
            let num_elements = u64::from(desc[4]);
            let stride = u64::from(if desc[5] == 0 { 4 } else { desc[5] });
            (
                first_element.saturating_mul(stride),
                num_elements.saturating_mul(stride),
            )
        } else {
            (0, 0)
        };
        let address = base_address.saturating_add(byte_offset);
        let (resource, pointer, size) =
            resolve_vulkan_placed_buffer_address(address, byte_size, kind)?;
        return Ok(Some((resource, pointer, size, writable)));
    }
    let (resource, pointer, size) = match view {
        Some(View::Constant(address, size)) => {
            resolve_vulkan_buffer_address_for_kind(address, u64::from(size), kind)?
        }
        Some(View::Shader(resource, description)) => {
            resolve_vulkan_resource_buffer_view(resource as This, description, kind)?
        }
        Some(View::Unordered(resource, _, description)) => {
            resolve_vulkan_resource_buffer_view(resource as This, description, kind)?
        }
        Some(_) => anyhow::bail!("descriptor kind is not a supported buffer view"),
        None => {
            anyhow::ensure!(handle != 0, "root buffer descriptor was not set");
            resolve_vulkan_buffer_address_for_kind(handle, 0, kind)?
        }
    };
    Ok(Some((resource, pointer, size, writable)))
}

#[cfg(not(windows))]
fn run_vk_clear(
    resource: This,
    color: [f32; 4],
    rects: &[(i32, i32, i32, i32)],
) -> anyhow::Result<()> {
    let cleared = crate::resource::with_vulkan_image(resource, |image, context| {
        let mut vk_rects = Vec::with_capacity(rects.len());
        for &(left, top, right, bottom) in rects {
            let x0 = left.clamp(0, image.width as i32);
            let y0 = top.clamp(0, image.height as i32);
            let x1 = right.clamp(0, image.width as i32);
            let y1 = bottom.clamp(0, image.height as i32);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            vk_rects.push(ash::vk::ClearRect {
                rect: ash::vk::Rect2D {
                    offset: ash::vk::Offset2D { x: x0, y: y0 },
                    extent: ash::vk::Extent2D {
                        width: (x1 - x0) as u32,
                        height: (y1 - y0) as u32,
                    },
                },
                base_array_layer: 0,
                layer_count: 1,
            });
        }
        if !rects.is_empty() && vk_rects.is_empty() {
            return Ok(());
        }
        image.clear_color(context, color, &vk_rects)
    })?;
    anyhow::ensure!(
        cleared.is_some(),
        "render-target clear references no texture"
    );
    crate::resource::note_vulkan_present_target(resource);
    Ok(())
}

#[cfg(not(windows))]
fn run_vk_clear_depth(
    resource: This,
    flags: u32,
    depth: f32,
    stencil: u32,
    rects: &[(i32, i32, i32, i32)],
) -> anyhow::Result<()> {
    let cleared = crate::resource::with_vulkan_image(resource, |image, context| {
        let mut vk_rects = Vec::with_capacity(rects.len());
        for &(left, top, right, bottom) in rects {
            let x0 = left.clamp(0, image.width as i32);
            let y0 = top.clamp(0, image.height as i32);
            let x1 = right.clamp(0, image.width as i32);
            let y1 = bottom.clamp(0, image.height as i32);
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            vk_rects.push(ash::vk::ClearRect {
                rect: ash::vk::Rect2D {
                    offset: ash::vk::Offset2D { x: x0, y: y0 },
                    extent: ash::vk::Extent2D {
                        width: (x1 - x0) as u32,
                        height: (y1 - y0) as u32,
                    },
                },
                base_array_layer: 0,
                layer_count: 1,
            });
        }
        if !rects.is_empty() && vk_rects.is_empty() {
            return Ok(());
        }
        image.clear_depth(context, depth, stencil, flags, &vk_rects)
    })?;
    anyhow::ensure!(cleared.is_some(), "depth clear references no texture");
    Ok(())
}

#[cfg(not(windows))]
fn run_vk_barrier() -> anyhow::Result<bool> {
    let Ok(vk) = crate::vulkan::context() else {
        return Ok(false);
    };
    vk.memory_barrier_sync()?;
    Ok(true)
}

fn count_draw() {
    DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(not(windows))]
type SkippedVulkanDraws = std::collections::BTreeMap<&'static str, (u64, Option<String>)>;

#[cfg(not(windows))]
static SKIPPED_VULKAN_DRAWS: std::sync::OnceLock<std::sync::Mutex<SkippedVulkanDraws>> =
    std::sync::OnceLock::new();

#[cfg(not(windows))]
fn record_skipped_vulkan_draw(reason: &'static str, detail: Option<String>) {
    let skipped = SKIPPED_VULKAN_DRAWS.get_or_init(Default::default);
    skipped
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entry(reason)
        .and_modify(|(count, _)| *count += 1)
        .or_insert((1, detail));
}

#[cfg(not(windows))]
pub(crate) fn report_skipped_vulkan_draws(frame: u64) {
    use std::sync::atomic::{AtomicBool, Ordering};

    static REPORTED: AtomicBool = AtomicBool::new(false);
    let Some(skipped) = SKIPPED_VULKAN_DRAWS.get() else {
        return;
    };
    let reasons: Vec<_> = skipped
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .iter()
        .map(|(reason, (count, detail))| (*reason, *count, detail.clone()))
        .collect();
    if !reasons.is_empty() && !REPORTED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            frame,
            reasons = ?reasons,
            "Vulkan draws have been skipped; first observed reasons and totals"
        );
    }
}

#[cfg(not(windows))]
fn warn_vulkan_draw() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| tracing::warn!("this D3D12 draw entrypoint is not lowered to Vulkan"));
}

#[cfg(not(windows))]
fn warn_vulkan_dispatch() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| tracing::warn!("this D3D12 dispatch entrypoint is not lowered to Vulkan"));
}

/// Draws of the kinds the host does not run yet (indirect, mesh), and
/// dispatches, counted per frame for the log.
/// shortcut: dropped until their shaders translate (decision 0007).
#[cfg(not(windows))]
extern "win64" fn draw(_: This) {
    count_draw();
    warn_vulkan_draw();
}

/// `ExecuteIndirect(signature, max count, arguments, offset, count buffer,
/// offset)`. The title's signatures (title+0x2479466, 2026-11-24)
/// hold one argument each: draw (stride 16), indexed draw (20), dispatch
/// (12), mesh dispatch (12), and the console's single-pass dispatch, type
/// 105 (stride 12: the three group counts; its flags live in the
/// signature, the title passes none), run as a plain dispatch. They run
/// through the host's indirect execution (`State::execute_indirect`).
/// shortcut: signatures that change root arguments are dropped (logged
/// once per signature).
extern "win64" fn execute_indirect(
    this: This,
    signature: This,
    max: u32,
    arguments: This,
    offset: u64,
    count: This,
    count_offset: u64,
) {
    count_draw();
    let Some((stride, args)) = crate::signature::layout(signature) else {
        return;
    };
    let address = crate::resource::buffer_bytes(arguments).map(|(p, _)| p as u64 + offset);
    let counter = crate::resource::buffer_bytes(count).map(|(p, _)| p as u64 + count_offset);
    let mut ran = false;
    #[cfg(windows)]
    if let ([[kind, ..]], Some(address)) = (args, address)
        && (count.is_null() || counter.is_some())
    {
        const DISPATCH: u32 = 2;
        const DISPATCH_SINGLE: u32 = 105;
        let kind = if *kind == DISPATCH_SINGLE {
            DISPATCH
        } else {
            *kind
        };
        with_state(this, |list, s| {
            ran = s.execute_indirect(list, (kind, stride, max), address, counter);
        });
    } else {
        #[cfg(all(windows, feature = "diagnostics"))]
        crate::pipeline::note_why(format!(
            "indirect signature {args:?}: arguments in a buffer {}, count in a buffer {}",
            address.is_some(),
            count.is_null() || counter.is_some()
        ));
    }
    if ran {
        return;
    }
    INDIRECT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    static SEEN: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&(signature as usize)) {
        seen.push(signature as usize);
        tracing::info!(
            stride,
            ?args,
            max,
            address = ?address.map(|a| format!("{a:#x}")),
            counted = !count.is_null(),
            "indirect execution dropped (first time for this signature)"
        );
    }
}

/// Indirect executions dropped since the last call.
pub(crate) fn take_indirect() -> u64 {
    INDIRECT.swap(0, std::sync::atomic::Ordering::Relaxed)
}
static INDIRECT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn count_dispatch() {
    DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}
#[cfg(not(windows))]
extern "win64" fn dispatch(_: This) {
    count_dispatch();
    warn_vulkan_dispatch();
}
static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DISPATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Draws (any kind, mesh and indirect included) and compute dispatches
/// recorded since the last call.
pub(crate) fn take_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (DRAWS.swap(0, Relaxed), DISPATCHES.swap(0, Relaxed))
}

/// A GPU wait for a memory value: the list's commands after it run when
/// the 32 or 64 bits at `address` compare as asked with `reference`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ValueWait {
    address: u64,
    comparison: u32,
    reference: u64,
    wide: bool,
}

impl ValueWait {
    /// Whether the memory holds what is waited for now.
    /// shortcut: the comparison codes are taken to be the comparison
    /// functions' (1 never .. 8 always, value against reference); one not
    /// known counts as met, and so does memory that is not mapped.
    ///
    /// The value is read through the kernel, which reports memory that is
    /// not there instead of faulting (as the copies of title memory are
    /// read, `crate::host::copy_mapped`). Asking Windows first whether the
    /// memory is committed (`VirtualQuery`) walks the page tables to the
    /// end of the region: the title keeps these values in a 1.1 GB
    /// allocation (0xd00000000), where one question took about 8 ms, and a
    /// queue asks at every submission and every signal, for each queue that
    /// stands at a wait (the title has five queues). That was
    /// 1.0-2.2 s of every cutscene frame on the thread that submits (runs
    /// 36-49: "between its submissions ... kernel"; 47 of 110 looks at
    /// that thread in run 49 found it in this question).
    /// `VICTORY_WAIT_ASK=1` asks first, as before.
    pub(crate) fn met(&self) -> bool {
        #[cfg(all(windows, feature = "diagnostics"))]
        let started = std::time::Instant::now();
        let met = self.holds();
        #[cfg(all(windows, feature = "diagnostics"))]
        {
            use crate::copystat::{C, add};
            add(C::WaitChecks, 1);
            add(C::WaitCheckNs, started.elapsed().as_nanos() as u64);
        }
        met
    }

    fn holds(&self) -> bool {
        let bytes = if self.wide { 8 } else { 4 };
        if self.address == 0 {
            return true;
        }
        static ASK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        #[cfg(windows)]
        {
            if *ASK.get_or_init(|| std::env::var_os("VICTORY_WAIT_ASK").is_some_and(|v| v == "1"))
                && !crate::texture::committed(self.address as *const u8, bytes)
            {
                return true;
            }
            // The low `bytes` bytes; the rest stays zero.
            let mut raw = [0u8; 8];
            if !crate::host::read_into(self.address as *const u8, &mut raw[..bytes]) {
                return true;
            }
            self.holds_for(u64::from_le_bytes(raw))
        }
        #[cfg(not(windows))]
        {
            let _ = &ASK;
            let mut raw = [0u8; 8];
            // SAFETY: caller ensures mapped guest address is readable.
            unsafe {
                std::ptr::copy_nonoverlapping(self.address as *const u8, raw.as_mut_ptr(), bytes);
            }
            self.holds_for(u64::from_le_bytes(raw))
        }
    }

    /// Where the value waited for is: address and bytes.
    #[cfg(windows)]
    pub(crate) fn place(&self) -> (usize, usize) {
        (self.address as usize, if self.wide { 8 } else { 4 })
    }

    /// Whether the wait is met with `value` at its address (its low half
    /// for a 32-bit wait).
    pub(crate) fn holds_for(&self, value: u64) -> bool {
        let (value, reference) = if self.wide {
            (value, self.reference)
        } else {
            (value & 0xFFFF_FFFF, self.reference & 0xFFFF_FFFF)
        };
        match self.comparison {
            1 => false,
            2 => value < reference,
            3 => value == reference,
            4 => value <= reference,
            5 => value > reference,
            6 => value != reference,
            7 => value >= reference,
            _ => true,
        }
    }
}

/// The waits lists recorded since their last reset, by list.
static VALUE_WAITS: std::sync::Mutex<Vec<(usize, ValueWait)>> = std::sync::Mutex::new(Vec::new());

/// The waits of the submitted `lists` that are not met yet (taken from
/// them): what the console's GPU would stop at. The title orders work
/// between its queues this way (the title: the compute queue's
/// lighting passes wait for a value the graphics queue's depth pass writes
/// at the bottom of the pipe; run at once, they read a cleared depth
/// buffer and nothing was lit).
/// shortcut: a wait holds its whole list (and submission) back, not only
/// the commands after it.
pub(crate) fn unmet_waits(lists: &[This]) -> Vec<ValueWait> {
    let mut waits = VALUE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let mut unmet = Vec::new();
    waits.retain(|&(list, wait)| {
        if !lists.iter().any(|&l| l as usize == list) {
            return true;
        }
        if !wait.met() {
            unmet.push(wait);
        }
        false
    });
    unmet
}

/// The waits each of the submitted `lists` recorded (taken from them),
/// met or not, at the list's first place in the submission.
#[cfg(windows)]
pub(crate) fn waits_by_list(lists: &[This]) -> Vec<Vec<ValueWait>> {
    let mut waits = VALUE_WAITS.lock().unwrap_or_else(|e| e.into_inner());
    let mut by = vec![Vec::new(); lists.len()];
    waits.retain(
        |&(list, wait)| match lists.iter().position(|&l| l as usize == list) {
            Some(i) => {
                by[i].push(wait);
                false
            }
            None => true,
        },
    );
    by
}

fn wait_for(this: This, address: u64, comparison: u32, reference: u64, wide: bool) {
    let wait = ValueWait {
        address,
        comparison,
        reference,
        wide,
    };
    static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
        tracing::info!(
            address = format_args!("{address:#x}"),
            comparison,
            reference,
            wide,
            met = wait.met(),
            "a list waits for a memory value"
        );
    }
    #[cfg(all(windows, feature = "diagnostics"))]
    if let Some(host) = host_list(this) {
        crate::capture::op(std::ptr::from_ref(host) as usize, || {
            format!(
                "WAIT VALUE at {address:#x} comparison {comparison} reference {reference:#x} wide {wide} met {}",
                wait.met()
            )
        });
    }
    // The list is cut here, and the wait stands before what follows.
    #[cfg(windows)]
    if crate::queue::cuts() {
        cut(this, wait);
        return;
    }
    VALUE_WAITS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((this as usize, wait));
}
extern "win64" fn wait_value(this: This, address: u64, comparison: u32, reference: u64) {
    wait_for(this, address, comparison, reference, false);
}
extern "win64" fn wait_value64(this: This, address: u64, comparison: u32, reference: u64) {
    wait_for(this, address, comparison, reference, true);
}

/// The enhanced barriers `(group count, groups)`: buffer, texture and
/// global barriers with layouts instead of states. Every host use of a
/// title texture (clears, copies) moves its host copy to the state it needs
/// first, so only their ordering matters: one barrier on every shader
/// write (the title's buffer barriers order compute passes).
extern "win64" fn barrier_groups(this: This, count: u32, _groups: *const u8) {
    // Diagnostics: counted, and left out under `VICTORY_BARRIER_TEST=groups`.
    #[cfg(all(windows, feature = "diagnostics"))]
    if count > 0 {
        crate::copystat::add(crate::copystat::C::WaitsForGroups, 1);
        if crate::copystat::barrier_test() & 1 != 0 {
            return;
        }
    }
    #[cfg(windows)]
    if count > 0
        && let Some(list) = host_list(this)
    {
        use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
        with_state(this, |_, state| state.synced());
        // SAFETY: the same layout; no resource named.
        let barrier =
            unsafe { std::mem::transmute::<Barrier, D3D12_RESOURCE_BARRIER>(UAV_BARRIER) };
        // SAFETY: an open list.
        unsafe { list.list.barriers(&[barrier]) };
    }
    #[cfg(not(windows))]
    let _ = (this, count);
}

/// The bottom-of-pipe value writes `(address, value, flush, flags)`, 32 and
/// 64 bits: done when the list has run, as the GPU would. Flag 1 writes the
/// GPU timestamp instead (64-bit form), flag 2 the system timestamp.
extern "win64" fn write32(this: This, address: u64, value: u32, _flush: u32, _flags: u32) {
    defer_write(this, address, Written::Value(u64::from(value)), 4);
    value_written(this, address, u64::from(value));
}
extern "win64" fn write64(this: This, address: u64, value: u64, _flush: u32, flags: u32) {
    const GPU_TIMESTAMP: u32 = 1;
    const SYSTEM_TIMESTAMP: u32 = 2;
    let what = match flags {
        GPU_TIMESTAMP => Written::GpuTimestamp,
        SYSTEM_TIMESTAMP => Written::SystemTimestamp,
        _ => Written::Value(value),
    };
    defer_write(this, address, what, 8);
    if let Written::Value(value) = what {
        value_written(this, address, value);
    }
}

/// The title wrote a value at the bottom of the pipe (not a timestamp, not
/// a query result): listed (diagnostics), and with `VICTORY_CUT_WRITES=1`
/// the host list is cut right behind it, so that the value is stored when
/// the card has run the list up to there, as on the console, and not when
/// the whole list has run. Lists of other queues wait for these values
/// (the title: the compute list that builds the depth pyramid
/// waits for one, and the meshlet culling of the same frame reads that
/// pyramid). Off by default: every such write then ends a host list, and
/// each part is a submission of its own.
fn value_written(this: This, address: u64, value: u64) {
    #[cfg(windows)]
    {
        if address == 0 || this.is_null() {
            return;
        }
        #[cfg(not(feature = "diagnostics"))]
        let _ = value;
        #[cfg(feature = "diagnostics")]
        if let Some(host) = host_list(this) {
            crate::capture::op(std::ptr::from_ref(host) as usize, || {
                format!("WRITE VALUE at {address:#x} value {value:#x}")
            });
        }
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("VICTORY_CUT_WRITES").is_some_and(|v| v == "1"))
            || !crate::queue::cuts()
        {
            return;
        }
        // SAFETY: the title passes one of our lists; a list is recorded by
        // one thread at a time and is not submitted while it records.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let Some(current) = list.host.as_ref() else {
            return;
        };
        let Some(fresh) = fresh_list() else {
            return;
        };
        current.close();
        if let Some(done) = list.host.replace(fresh) {
            // The part so far keeps its waits; nothing stands before the
            // next one but this part itself.
            let waits = std::mem::take(&mut list.gate);
            list.earlier.push(Part { waits, host: done });
        }
        if let Some(host) = list.host.as_ref() {
            list.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .replay(host);
        }
    }
    #[cfg(not(windows))]
    let _ = (this, address, value);
}

fn defer_write(this: This, address: u64, what: Written, bytes: usize) {
    if address == 0 {
        return;
    }
    #[cfg(windows)]
    if let Some(list) = host_list(this) {
        list.defer_write(address as *mut u8, what, bytes);
        return;
    }
    let _ = this;
    // Without a host GPU nothing runs later: write now.
    what.write(address as *mut u8, bytes);
}

/// The list methods by their slot in older titles' lists (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, list 1, graphics list 96
/// (59 as on PC, then console ones), then versions 1-6 (6 + 1 + 1 + 11 + 3
/// + 13): 140 slots.
const METHODS: [(usize, *const ()); 52] = [
    (0, list_query as *const ()),
    (2, list_release as *const ()),
    (7, object::parent_device as *const ()),        // 0x38
    (8, list_type as *const ()),                    // 0x40
    (9, close as *const ()),                        // 0x48
    (10, reset as *const ()),                       // 0x50
    (12, state::draw as *const ()),                 // 0x60 instanced
    (13, state::draw_indexed as *const ()),         // 0x68 indexed
    (14, state::dispatch as *const ()),             // 0x70
    (15, copy_buffer_region as *const ()),          // 0x78
    (16, copy_texture_region as *const ()),         // 0x80
    (17, copy_resource as *const ()),               // 0x88
    (19, resolve as *const ()),                     // 0x98
    (20, state::topology as *const ()),             // 0xa0
    (21, state::viewports as *const ()),            // 0xa8
    (22, state::scissors as *const ()),             // 0xb0
    (23, state::blend_factor as *const ()),         // 0xb8
    (24, state::stencil_ref as *const ()),          // 0xc0
    (25, set_pipeline as *const ()),                // 0xc8
    (26, barrier as *const ()),                     // 0xd0
    (32, state::heaps as *const ()),                // 0x100
    (33, set_compute_root_signature as *const ()),  // 0x108 compute root signature
    (34, set_graphics_root_signature as *const ()), // 0x110 graphics root signature
    (35, state::compute_table as *const ()),        // 0x118
    (36, state::graphics_table as *const ()),       // 0x120
    (37, state::compute_constant as *const ()),     // 0x128
    (38, state::graphics_constant as *const ()),    // 0x130
    (39, state::compute_constants as *const ()),    // 0x138
    (40, state::graphics_constants as *const ()),   // 0x140
    (41, state::compute_view as *const ()),         // 0x148 CBV
    (42, state::graphics_view as *const ()),        // 0x150 CBV
    (43, state::compute_view as *const ()),         // 0x158 SRV
    (44, state::graphics_view as *const ()),        // 0x160 SRV
    (45, state::compute_view as *const ()),         // 0x168 UAV
    (46, state::graphics_view as *const ()),        // 0x170 UAV
    (47, state::index_buffer as *const ()),         // 0x178
    (48, state::vertex_buffers as *const ()),       // 0x180
    (50, state::targets as *const ()),              // 0x190
    (51, clear_dsv as *const ()),                   // 0x198
    (52, clear_rtv as *const ()),                   // 0x1a0
    (59, execute_indirect as *const ()),            // 0x1d8 indirect
    (60, copy_memory as *const ()),                 // 0x1e0
    (68, state::depth_bounds as *const ()),         // 0x220 depth bounds
    (69, write32 as *const ()),                     // 0x228
    (70, write64 as *const ()),                     // 0x230
    (71, wait_value as *const ()),                  // 0x238, 32 bits
    (72, wait_value64 as *const ()),                // 0x240, 64 bits
    (73, ignored_state as *const ()),               // 0x248 pixel shader depth order
    (83, copy_texture_region_x as *const ()),       // 0x298
    (84, copy_resource_x as *const ()),             // 0x2a0
    (124, ignored_state as *const ()),              // 0x3e0 shading rate
    (127, state::dispatch_mesh as *const ()),       // 0x3f8 mesh dispatch
];
/// The rest of [`METHODS`], kept apart only to stay readable.
const MORE_METHODS: [(usize, *const ()); 9] = [
    (28, query_mark as *const ()),             // 0xe0 BeginQuery
    (29, query_mark as *const ()),             // 0xe8 EndQuery
    (30, resolve_queries as *const ()),        // 0xf0
    (78, dispatch_x as *const ()),             // 0x270
    (98, state::dispatch_mesh_x as *const ()), // 0x310
    (99, driver_hint as *const ()),            // 0x318
    // Pipeline syncs at the top and bottom of the pipe, 0x408 and 0x410.
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, reset_x as *const ()), // 0x448
];

/// Newer titles' lists have two more methods in the console part of the
/// base list, after the clears (0x198/0x1a0 as before) and before
/// ExecuteIndirect, which moved from 0x1d8 to 0x1e8: every slot from 0x1d8
/// on is two later (taken here as starting exactly at 0x1d8). Inferred from
/// The title's call shapes: ExecuteIndirect 0x1e8, bottom-of-pipe
/// writes 0x238/0x240, waits 0x248/0x250, depth bounds 0x230, shading rate
/// 0x3f0/0x400, syncs 0x418/0x420, ResetX 0x458 (asserts on failure).
const fn newer_slot(slot: usize) -> usize {
    if slot >= 59 { slot + 2 } else { slot }
}

/// Methods only newer titles' lists have. 0x490: the enhanced barrier
/// `(group count, groups)`, with 16-byte groups `(type, count, barriers)`
/// and 40-byte buffer barriers (title+0x95e0 builds them). 0x470 `(u64)`,
/// called from the title's state flush with its result unused.
/// shortcut: 0x470's purpose is unknown; ignored until a title shows it
/// matters.
const NEWER_METHODS: [(usize, *const ()); 3] = [
    (142, ignored_state as *const ()),
    (146, barrier_groups as *const ()),
    (148, allocate_upload as *const ()),
];

const fn list_table(newer: bool) -> [*const (); 160] {
    let mut f = object::d3d12_object(object::missing_table::<LIST, 160>());
    let mut i = 0;
    while i < METHODS.len() + MORE_METHODS.len() {
        let (slot, method) = if i < METHODS.len() {
            METHODS[i]
        } else {
            MORE_METHODS[i - METHODS.len()]
        };
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    let mut i = 0;
    while newer && i < NEWER_METHODS.len() {
        f[NEWER_METHODS[i].0] = NEWER_METHODS[i].1;
        i += 1;
    }
    f
}

/// Every slot up to the limit exists and logs, for the methods newer
/// titles add.
static LIST_FUNCTIONS: Table<160> = Table(list_table(false));
static NEWER_LIST_FUNCTIONS: Table<160> = Table(list_table(true));
/// Of lists whose calls are written down.
#[cfg(windows)]
static THIN_FUNCTIONS: Table<160> = Table(thin::table(false));
#[cfg(windows)]
static NEWER_THIN_FUNCTIONS: Table<160> = Table(thin::table(true));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object::slot;

    #[cfg(not(windows))]
    #[test]
    fn gdk_memory_copy_handles_overlapping_ranges() {
        let mut bytes: [u8; 32] = std::array::from_fn(|index| index as u8);
        let mut expected = bytes;
        expected.copy_within(0..24, 4);
        let address = bytes.as_mut_ptr() as u64;
        copy_process_memory(address + 4, address, 24).expect("copy forwards");
        assert_eq!(bytes, expected);

        bytes = std::array::from_fn(|index| index as u8);
        expected = bytes;
        expected.copy_within(4..28, 0);
        copy_process_memory(address, address + 4, 24).expect("copy backwards");
        assert_eq!(bytes, expected);
    }

    #[cfg(not(windows))]
    #[test]
    fn gdk_memory_copy_executes_in_command_list_order() {
        let list = boxed(0, std::ptr::null(), false);
        let list_ptr = (&*list as *const List).cast::<crate::object::Object>();
        let source: Box<[u8]> = (0..64).map(|byte| byte as u8).collect();
        let mut destination = vec![0u8; 64].into_boxed_slice();
        copy_memory(
            list_ptr,
            destination.as_mut_ptr() as u64,
            source.as_ptr() as u64,
            destination.len() as u64,
            0,
        );
        assert!(destination.iter().all(|&byte| byte == 0));

        crate::queue::execute(std::ptr::null(), 1, &list_ptr);
        assert_eq!(&*destination, &*source);
    }

    #[cfg(not(windows))]
    #[test]
    fn caps_unbounded_storage_buffer_ranges() {
        use victory_shader::emit::spirv::SpirvDescriptorKind as Kind;

        assert_eq!(
            bounded_vulkan_buffer_range(0x8bab_0000, 0, Kind::StorageBuffer).unwrap(),
            MAX_STORAGE_BUFFER_WINDOW
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn caps_uniform_buffer_ranges_at_64_kib() {
        use victory_shader::emit::spirv::SpirvDescriptorKind as Kind;

        assert_eq!(
            bounded_vulkan_buffer_range(0x8bab_0000, 0, Kind::UniformBuffer).unwrap(),
            MAX_UNIFORM_BUFFER_WINDOW
        );
        assert_eq!(
            bounded_vulkan_buffer_range(0x8bab_0000, 0x8bab_0000, Kind::UniformBuffer).unwrap(),
            MAX_UNIFORM_BUFFER_WINDOW
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn resolves_placed_buffer_descriptors_from_their_gpu_address() {
        use crate::descriptor::View;
        use crate::root::{VulkanRootParameter, VulkanRootParameterKind};
        use victory_shader::emit::spirv::SpirvDescriptorKind as Kind;

        let mut backing = Box::new([0u8; 128]);
        let base_address = backing.as_mut_ptr() as u64;
        let mut resource = [0u32; 14];
        resource[0] = 1;
        let mut desc = [0u32; 16];
        desc[1] = 1;
        desc[2] = 2;
        desc[4] = 20;
        desc[5] = 4;
        desc[10] = base_address as u32;
        desc[11] = (base_address >> 32) as u32;
        let root_parameter = VulkanRootParameter {
            kind: VulkanRootParameterKind::Uav {
                shader_register: 0,
                register_space: 0,
            },
            visibility: 0,
        };

        let (resolved_resource, pointer, size, writable) = resolve_vulkan_buffer_binding(
            Some(View::Placed(true, resource, desc)),
            0,
            &root_parameter,
            Kind::StorageBuffer,
        )
        .unwrap()
        .unwrap();
        assert!(resolved_resource.is_null());
        assert_eq!(pointer, unsafe { backing.as_mut_ptr().add(8) });
        assert_eq!(size, 80);
        assert!(writable);

        desc[2] = 0;
        desc[4] = u32::MAX;
        let (_, _, size, writable) = resolve_vulkan_buffer_binding(
            Some(View::Placed(false, resource, desc)),
            0,
            &root_parameter,
            Kind::UniformBuffer,
        )
        .unwrap()
        .unwrap();
        assert_eq!(size, MAX_UNIFORM_BUFFER_WINDOW);
        assert!(!writable);

        let (_, _, size, _) = resolve_vulkan_buffer_binding(
            Some(View::Placed(true, resource, desc)),
            0,
            &root_parameter,
            Kind::StorageBuffer,
        )
        .unwrap()
        .unwrap();
        assert_eq!(size, MAX_STORAGE_BUFFER_WINDOW);

        desc[10] = 0;
        desc[11] = 0;
        assert!(
            resolve_vulkan_buffer_binding(
                Some(View::Placed(true, resource, desc)),
                0,
                &root_parameter,
                Kind::StorageBuffer,
            )
            .unwrap()
            .is_none()
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn maps_d3d12_xbox_adjacency_and_patch_topologies() {
        use ash::vk::PrimitiveTopology as VkTopology;

        assert_eq!(vulkan_primitive_topology(17), Some(VkTopology::TRIANGLE_LIST));
        assert_eq!(vulkan_primitive_topology(19), Some(VkTopology::TRIANGLE_LIST));
        assert_eq!(
            vulkan_primitive_topology(10),
            Some(VkTopology::LINE_LIST_WITH_ADJACENCY)
        );
        assert_eq!(
            vulkan_primitive_topology(11),
            Some(VkTopology::LINE_STRIP_WITH_ADJACENCY)
        );
        assert_eq!(
            vulkan_primitive_topology(12),
            Some(VkTopology::TRIANGLE_LIST_WITH_ADJACENCY)
        );
        assert_eq!(
            vulkan_primitive_topology(13),
            Some(VkTopology::TRIANGLE_STRIP_WITH_ADJACENCY)
        );
        for topology in [33, 48, 64] {
            assert_eq!(
                vulkan_primitive_topology(topology),
                Some(VkTopology::PATCH_LIST)
            );
        }
        assert_eq!(vulkan_primitive_topology(65), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn identifies_non_fatal_vk_command_errors() {
        assert!(is_untranslatable_graphics_pipeline(&anyhow::anyhow!(
            UNTRANSLATABLE_GRAPHICS_PIPELINE
        )));
        assert!(!is_untranslatable_graphics_pipeline(&anyhow::anyhow!(
            "unsupported D3D12 primitive topology 17"
        )));
        assert!(is_non_fatal_vk_command_error(&anyhow::anyhow!(
            "pipeline does not have a translatable compute shader"
        )));
        assert!(is_non_fatal_vk_command_error(&anyhow::anyhow!(
            "missing D3D12 view at descriptor 0x1234"
        )));
        assert!(!is_non_fatal_vk_command_error(&anyhow::anyhow!(
            "submitting recorded Vulkan buffer copies failed"
        )));
    }

    #[cfg(not(windows))]
    #[test]
    fn deduplicates_skipped_command_warnings_by_command_and_error() {
        let mut warned = std::collections::HashSet::new();
        assert!(remember_skipped_vk_command(
            &mut warned,
            "draw",
            "missing descriptor"
        ));
        assert!(!remember_skipped_vk_command(
            &mut warned,
            "draw",
            "missing descriptor"
        ));
        assert!(remember_skipped_vk_command(
            &mut warned,
            "dispatch",
            "missing descriptor"
        ));
        assert!(remember_skipped_vk_command(
            &mut warned,
            "draw",
            "shader translation failed"
        ));

        for index in 3..MAX_SKIPPED_VK_COMMAND_WARNINGS {
            assert!(remember_skipped_vk_command(
                &mut warned,
                "dispatch",
                &format!("error {index}")
            ));
        }
        assert_eq!(warned.len(), MAX_SKIPPED_VK_COMMAND_WARNINGS);
        assert!(!remember_skipped_vk_command(
            &mut warned,
            "dispatch",
            "additional unique error"
        ));
    }

    #[cfg(not(windows))]
    #[test]
    fn null_descriptor_handles_resolve_to_zero_fallback_bindings() {
        let Ok(context) = crate::vulkan::context() else {
            eprintln!("Skipping null-descriptor fallback test: no Vulkan 1.3 device");
            return;
        };
        use crate::vulkan::shader::DescriptorValue;
        use victory_shader::emit::spirv::SpirvDescriptorKind as Kind;

        assert!(crate::descriptor::view(0).is_none());
        let mut temporary = TemporaryVkBindings::new(context);
        for kind in [Kind::UniformBuffer, Kind::StorageBuffer] {
            let VkTableBinding::Fallback(DescriptorValue::Buffer(info)) =
                resolve_vk_table_binding(0, kind, &mut temporary).expect("zero buffer fallback")
            else {
                panic!("{kind:?} should resolve to a buffer");
            };
            assert_ne!(info.buffer, ash::vk::Buffer::null());
            assert_eq!(info.offset, 0);
            assert_eq!(info.range, 256);
        }
        assert_eq!(temporary.zero_buffer_storage.len(), 2);
        assert!(
            temporary
                .zero_buffer_storage
                .iter()
                .all(|buffer| buffer.iter().all(|&byte| byte == 0))
        );

        let image_kinds = [
            Kind::SampledImage2d,
            Kind::SampledImage3d,
            Kind::SampledImageCube,
            Kind::SampledImage2dArray,
            Kind::StorageImage1d,
            Kind::StorageImage2d,
            Kind::StorageImage3d,
            Kind::StorageImage1dArray,
            Kind::StorageImage2dArray,
        ];
        for kind in image_kinds {
            let VkTableBinding::Fallback(DescriptorValue::Image(info)) =
                resolve_vk_table_binding(0, kind, &mut temporary).expect("black image fallback")
            else {
                panic!("{kind:?} should resolve to an image");
            };
            assert_ne!(info.image_view, ash::vk::ImageView::null());
            let expected_layout = if matches!(
                kind,
                Kind::StorageImage1d
                    | Kind::StorageImage2d
                    | Kind::StorageImage3d
                    | Kind::StorageImage1dArray
                    | Kind::StorageImage2dArray
            ) {
                ash::vk::ImageLayout::GENERAL
            } else {
                ash::vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
            };
            assert_eq!(info.image_layout, expected_layout);
        }
        let null_uav = crate::descriptor::View::Unordered(0, 0, None);
        let (info, resource) = crate::list::resolve_vk_image_binding(
            Some(&null_uav),
            Kind::StorageImage2d,
            &mut temporary,
        )
        .expect("null UAV fallback");
        assert!(resource.is_none());
        assert_ne!(info.image_view, ash::vk::ImageView::null());
        assert_eq!(info.image_layout, ash::vk::ImageLayout::GENERAL);
        let buffer = crate::resource::test_buffer(64);
        let buffer_view = crate::descriptor::View::Shader(buffer as usize, None);
        let (info, resource) = crate::list::resolve_vk_image_binding(
            Some(&buffer_view),
            Kind::StorageImage2d,
            &mut temporary,
        )
        .expect("buffer view should resolve to a zero image fallback");
        assert!(resource.is_none());
        assert_ne!(info.image_view, ash::vk::ImageView::null());
        crate::object::release_interface(buffer);
        let VkTableBinding::Fallback(DescriptorValue::Image(info)) =
            resolve_vk_table_binding(0, Kind::Sampler, &mut temporary)
                .expect("default sampler fallback")
        else {
            panic!("sampler should resolve to an image descriptor");
        };
        assert_ne!(info.sampler, ash::vk::Sampler::null());

        let image = temporary
            .fallback_images
            .iter_mut()
            .find_map(|(kind, image)| (*kind == Kind::StorageImage2d).then_some(image))
            .expect("fallback image should be created");
        assert_eq!(image.readback_rgba(context).expect("black image readback"), [0; 4]);
    }

    #[cfg(not(windows))]
    #[test]
    fn submitted_buffer_copy_is_deferred_and_executed_by_vulkan() {
        let Ok(_) = crate::vulkan::context() else {
            eprintln!("Skipping Vulkan command-list test: no Vulkan 1.3 device");
            return;
        };
        let src = crate::resource::test_buffer(65536);
        let dst = crate::resource::test_buffer(65536);
        let (src_ptr, _) = crate::resource::buffer_bytes(src).unwrap();
        let (dst_ptr, _) = crate::resource::buffer_bytes(dst).unwrap();
        unsafe {
            src_ptr.add(4).cast::<u32>().write_unaligned(0x1234_5678);
            dst_ptr.add(12).cast::<u32>().write_unaligned(0);
        }

        let list = boxed(0, std::ptr::null(), false);
        let list_ptr = (&*list as *const List).cast::<crate::object::Object>();
        copy_buffer_region(list_ptr, dst, 12, src, 4, 4);
        let uav_barrier = Barrier {
            kind: 2,
            flags: 0,
            first: std::ptr::null(),
            second: 0,
            last: 0,
        };
        barrier(list_ptr, 1, &uav_barrier);
        assert_eq!(unsafe { dst_ptr.add(12).cast::<u32>().read_unaligned() }, 0);

        crate::queue::execute(std::ptr::null(), 1, &list_ptr);
        assert_eq!(
            unsafe { dst_ptr.add(12).cast::<u32>().read_unaligned() },
            0x1234_5678
        );
        let mut fence = std::ptr::null();
        assert_eq!(
            crate::fence::create(
                std::ptr::null(),
                0,
                0,
                &crate::fence::FENCE_IIDS[0],
                &mut fence,
            ),
            S_OK
        );
        assert_eq!(crate::queue::signal(std::ptr::null(), fence, 1), S_OK);
        assert_eq!(crate::fence::completed(fence), 1);

        drop(list);
        assert_eq!(
            slot::<extern "win64" fn(This) -> u32>(fence, 0x10)(fence),
            0
        );
        for resource in [src, dst] {
            assert_eq!(
                slot::<extern "win64" fn(This) -> u32>(resource, 0x10)(resource),
                0
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn vulkan_copy_reads_back_staging_memory_for_unaligned_host_buffers() {
        let Ok(_) = crate::vulkan::context() else {
            eprintln!("Skipping Vulkan staging test: no Vulkan 1.3 device");
            return;
        };
        let mut src = vec![0u8; 64];
        let mut dst = vec![0u8; 64];
        src[8..16].copy_from_slice(&0xfeed_face_cafe_beefu64.to_ne_bytes());
        let plan = VkCopyPlan {
            src: src.as_mut_ptr(),
            src_size: src.len() as u64,
            src_offset: 8,
            dst: dst.as_mut_ptr(),
            dst_size: dst.len() as u64,
            dst_offset: 24,
            len: 8,
        };

        assert!(run_vk_copy_plans(&[plan]).expect("Vulkan staging copy"));
        assert_eq!(&dst[24..32], &0xfeed_face_cafe_beefu64.to_ne_bytes());
    }

    #[test]
    fn every_inline_command_falls_back_to_the_table() {
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let mut list = null;
        let hr = create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list);
        assert_eq!(hr, S_OK);
        // What the title's inline draw checks: put < draw limit.
        // SAFETY: the list is 0x560 bytes.
        let (put, draw_limit, api_limit) = unsafe {
            let at = |o: usize| list.cast::<u8>().add(o).cast::<u64>().read();
            (at(0x18), at(0x28), at(0x30))
        };
        assert!(put >= draw_limit && put >= api_limit);
        // The console's ID3D12GraphicsCommandList6, as the title asks.
        let mut same = null;
        assert_eq!(list_query(list, &LIST_IIDS[7], &mut same), S_OK);
        assert_eq!(same, list);
        assert_eq!(slot::<extern "win64" fn(This) -> u32>(list, 0x10)(list), 1);
        assert_eq!(slot::<extern "win64" fn(This) -> u32>(list, 0x40)(list), 0);
        assert_eq!(
            slot::<extern "win64" fn(This) -> HRESULT>(list, 0x48)(list),
            S_OK
        );
        // List-owned upload memory: aligned, writable, gone at reset.
        let p = allocate_upload(list, 40, 0x100);
        assert!(!p.is_null() && (p as usize).is_multiple_of(0x100));
        // SAFETY: 40 bytes were handed out.
        unsafe { p.write_bytes(0xab, 40) };
        assert!(
            allocate_upload(list, 8, 0x30).is_null(),
            "not a power of two"
        );
        assert_eq!(reset(list, allocator, null), S_OK);
        // SAFETY: the list is ours.
        assert!(
            unsafe { &(*list.cast::<List>()).uploads }
                .lock()
                .unwrap()
                .is_empty()
        );
        let release = |o: This| slot::<extern "win64" fn(This) -> u32>(o, 0x10)(o);
        assert_eq!(release(list), 0);
        assert_eq!(release(allocator), 0);
    }

    /// An offset near `u64::MAX` must not overflow and write outside the
    /// query destination buffer.
    #[test]
    fn resolve_queries_rejects_overflowing_offset() {
        let null = std::ptr::null();
        let mut allocator = null;
        assert_eq!(
            create_allocator(null, 0, &ALLOCATOR_IIDS[0], &mut allocator),
            S_OK
        );
        let mut list = null;
        assert_eq!(
            create_list(null, 0, 0, allocator, null, &LIST_IIDS[1], &mut list),
            S_OK
        );
        let buffer = crate::resource::test_buffer(64);
        // Used to overflow `offset + count * 8` (panic in debug, wrap in release).
        resolve_queries(list, null, 0, 0, 2, buffer, u64::MAX - 8);
        let release = |o: This| slot::<extern "win64" fn(This) -> u32>(o, 0x10)(o);
        for object in [buffer, list, allocator] {
            assert_eq!(release(object), 0);
        }
    }
}
