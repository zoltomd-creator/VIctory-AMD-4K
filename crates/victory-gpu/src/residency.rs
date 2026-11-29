//! Host-memory admission for speculative texture work and reusable upload storage.
//!
//! From codec-d/cool_fox (641835a4, fabb872a, c64fc9b4, 08e4574d, e94d277a; the
//! values of the last). Only with `VICTORY_RESIDENCY=1` ([`on`]): the memory
//! of the system is then asked once a second; below 3 GiB of free RAM or 4 GiB
//! of commit (out again above 5 / 6) texture prefetch is limited to 64 MiB a
//! frame and idle scratch and staging blocks are let go; below 1.5 GiB of
//! commit to 16 MiB; the texture pass stops below 512 MiB of commit, new
//! staging blocks for textures picked by index below 1 GiB. With 32 GiB of RAM
//! or less (or `VICTORY_RESIDENCY_LIMITED=1`) the budgets of a smaller PC.
//! Off, nothing here changes anything, except that for 500 ms after the card
//! refused memory (E_OUTOFMEMORY) the texture pass stops ([`upload_refused`]).
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const MIB: u64 = 1 << 20;

/// `VICTORY_RESIDENCY=1`: the memory budgets of this module (off by default).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_RESIDENCY").is_some_and(|v| v == "1"))
}
const GIB: u64 = 1 << 30;
static PRESSURED: AtomicBool = AtomicBool::new(false);
static HEADROOM: AtomicU64 = AtomicU64::new(u64::MAX);

fn memory_status() -> Option<MEMORYSTATUSEX> {
    // SAFETY: the API initializes the fields of a correctly sized structure.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status)
}

// The texture sweep may run for seconds inside a single submitted frame.
static NEXT_COMMIT_SAMPLE: AtomicU64 = AtomicU64::new(0);
static AVAILABLE_COMMIT: AtomicU64 = AtomicU64::new(u64::MAX);
static RETRY_UPLOAD_AT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn allocation_error(error: &windows::core::Error) {
    if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY {
        RETRY_UPLOAD_AT.fetch_max(crate::host::coarse_ms().saturating_add(500), Ordering::Relaxed);
    }
}

thread_local! {
    static STAGING_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn note_staging_deferred() {
    STAGING_DEFERRED.set(true);
}

pub(crate) fn take_staging_deferred() -> bool {
    STAGING_DEFERRED.replace(false)
}

pub(crate) fn upload_refused() -> bool {
    crate::host::coarse_ms() < RETRY_UPLOAD_AT.load(Ordering::Relaxed)
}

fn sample_commit(now: u64) -> u64 {
    let next = NEXT_COMMIT_SAMPLE.load(Ordering::Relaxed);
    if now >= next
        && NEXT_COMMIT_SAMPLE
            .compare_exchange(next, now.saturating_add(32), Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        && let Some(status) = memory_status()
    {
        AVAILABLE_COMMIT.store(status.ullAvailPageFile, Ordering::Relaxed);
    }
    AVAILABLE_COMMIT.load(Ordering::Relaxed)
}

fn has_upload_reserve(commit: u64, bake: bool) -> bool {
    // Keep a protective floor against Rust/game OOM aborts without starving
    // bindless world textures or one-shot ped decoration bakes when steady-state
    // commit headroom sits in the 1-4 GiB range on 32 GiB hosts.
    commit >= if bake { 256 * MIB } else { 512 * MIB }
}

fn has_growth_reserve_for(commit: u64, bake: bool, small_ram: bool) -> bool {
    // Growing a fresh 64 MiB upload block for speculative bindless prefetch
    // requires more headroom than reusing slices already committed inside the
    // staging pool. On 16 GiB RAM hosts, allow growth down to 768 MiB commit
    // so cutscene bursts do not stall face/character uploads while commit dips
    // to ~850-1000 MiB.
    let floor = if bake {
        256 * MIB
    } else if small_ram {
        768 * MIB
    } else {
        1024 * MIB
    };
    commit >= floor
}

#[cfg(test)]
fn has_growth_reserve(commit: u64, bake: bool) -> bool {
    has_growth_reserve_for(commit, bake, false)
}

/// Leave commit for game allocations and submissions already in flight while
/// still letting bindless textures and one-shot material bakes upload.
pub(crate) fn admit_texture_pass(bake: bool) -> bool {
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    if !on() {
        return true;
    }
    has_upload_reserve(sample_commit(now), bake)
}

/// Whether the staging allocator may commit a brand-new OS upload buffer
/// (reusing existing free ranges in already-committed pool blocks stays open
/// whenever `admit_texture_pass` is true).
pub(crate) fn allow_staging_growth(bake: bool) -> bool {
    if !on() {
        return true;
    }
    let now = crate::host::coarse_ms();
    if now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) {
        return false;
    }
    has_growth_reserve_for(sample_commit(now), bake, small_host_ram())
}

pub(crate) fn small_host_ram() -> bool {
    static SMALL: OnceLock<bool> = OnceLock::new();
    *SMALL.get_or_init(|| memory_status().is_some_and(|s| s.ullTotalPhys > 0 && s.ullTotalPhys <= 18 * GIB))
}

pub(crate) fn limited_host_ram() -> bool {
    static LIMITED: OnceLock<bool> = OnceLock::new();
    *LIMITED.get_or_init(|| {
        on() && (std::env::var_os("VICTORY_RESIDENCY_LIMITED").is_some_and(|v| v == "1")
            || memory_status().is_some_and(|s| s.ullTotalPhys <= 32 * GIB))
    })
}

fn next_pressure_for(was: bool, total_phys: u64, physical: u64, commit: u64) -> bool {
    if total_phys > 0 && total_phys <= 18 * GIB {
        // 16 GiB RAM hosts routinely sit at 0.8-2.0 GiB free physical RAM and
        // 1.2-2.0 GiB available commit during heavy cutscenes; keep the hard
        // critical_commit() shield intact while avoiding permanent PRESSURED
        // throttling that zeroes texstore RAM cache and caps prefetch.
        if was {
            physical < 1024 * MIB || commit < 1536 * MIB
        } else {
            physical <= 512 * MIB || commit <= 1024 * MIB
        }
    } else if was {
        physical < 5 * GIB || commit < 6 * GIB
    } else {
        physical <= 3 * GIB || commit <= 4 * GIB
    }
}

#[cfg(test)]
fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    next_pressure_for(was, 32 * GIB, physical, commit)
}

/// Called by the once-per-second submission sweep. A failed sample keeps the last good state.
pub(crate) fn refresh() {
    if !on() {
        return;
    }
    let Some(status) = memory_status() else { return };
    let (physical, commit) = (status.ullAvailPhys, status.ullAvailPageFile);
    HEADROOM.store(physical.min(commit), Ordering::Relaxed);
    let was = pressured();
    let pressure = next_pressure_for(was, status.ullTotalPhys, physical, commit);
    if pressure != was {
        PRESSURED.store(pressure, Ordering::Relaxed);
        if pressure {
            crate::texstore::trim();
            crate::texture::trim_linear_spares();
            crate::host::trim_send_spares();
            crate::shadow::trim_shadow_pools();
            crate::shadow::trim_snapshot_pool();
            tracing::warn!(
                pid = std::process::id(),
                frame = crate::frame::current(),
                physical_free_mib = physical >> 20,
                available_commit_mib = commit >> 20,
                buffer_mirror_span_mib = crate::shadow::live_span_bytes() >> 20,
                texture_staging_mib = crate::texture::live_staging_bytes() >> 20,
                spare_scratch_mib = crate::host::ALIVE[4].load(Ordering::Relaxed) >> 20,
                game_filled_gpu_texture_mib = crate::resource::KINDS[1].load(Ordering::Relaxed) >> 20,
                "host memory pressure: limiting texture prefetch and idle upload storage"
            );
        } else {
            tracing::info!(physical_free_mib = physical >> 20, available_commit_mib = commit >> 20, "host memory pressure cleared");
        }
    }
}

pub(crate) fn headroom() -> Option<u64> {
    let bytes = HEADROOM.load(Ordering::Relaxed);
    (bytes != u64::MAX).then_some(bytes)
}

pub(crate) fn pressured() -> bool {
    PRESSURED.load(Ordering::Relaxed)
}

/// How long host copies of placed textures whose title memory is no longer
/// mapped may stay cached, when the PC's own memory is tight: 5 s below a
/// quarter of RAM (at most 16 GiB left), however little is left. `None`: enough
/// host memory (or no sample: `VICTORY_RESIDENCY=1` takes them), keep the
/// card's rule.
///
/// The card's rule ([`crate::host::vram_keep`]) only looks at VRAM; on a 64 GB
/// host with 14 GB left it kept 12.8 GB of host textures, 5.2 GB of them for
/// title memory that was unmapped. Only unmapped copies are taken, so mapped,
/// hot textures keep the full cache (upstream VIctory-NVIDIA 91cd117).
/// `VICTORY_HOST_TEXTURE_SWEEP=0` restores the card-only rule.
pub(crate) fn host_texture_idle_ms() -> Option<u64> {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_HOST_TEXTURE_SWEEP").is_none_or(|v| v != "0")) {
        return None;
    }
    host_texture_idle_for(headroom()?, total_physical())
}

/// Whether the PC's memory is tight enough for [`host_texture_idle_ms`].
pub(crate) fn host_room_low() -> bool {
    host_texture_idle_ms().is_some()
}

fn total_physical() -> u64 {
    static TOTAL: OnceLock<u64> = OnceLock::new();
    *TOTAL.get_or_init(|| memory_status().map_or(0, |s| s.ullTotalPhys))
}

fn host_texture_idle_for(head: u64, total: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    let line = (total / 4).min(16 * GIB);
    // Always 5 s: the 1 s rule under 8 GiB of the original port is too
    // aggressive for a 16 GB PC, where headroom is routinely under 8 GiB.
    if head < line { Some(5_000) } else { None }
}

/// True when OS commit headroom is critically low (< 1.5 GiB, or < 768 MiB on
/// 16 GiB RAM hosts) or an allocation just failed with `E_OUTOFMEMORY`,
/// requiring emergency throttling.
pub(crate) fn critical_commit() -> bool {
    if !on() {
        return false;
    }
    let now = crate::host::coarse_ms();
    let floor = if small_host_ram() { 768 * MIB } else { 1536 * MIB };
    now < RETRY_UPLOAD_AT.load(Ordering::Relaxed) || sample_commit(now) < floor
}

/// A soft per-frame admission limit. A single texture can cross it. The
/// queue retains unserved slots so they can be retried on later frames.
pub(crate) fn prefetch_limit(bytes: u64, pressure: bool, critical: bool, limited: bool, staging: u64) -> u64 {
    if critical {
        bytes.min(16 << 20)
    } else if pressure || (limited && staging >= GIB) {
        bytes.min(64 << 20)
    } else {
        bytes
    }
}

/// Which copies the system should keep in the card's memory longest when the
/// process is over its budget there (`VICTORY_RESIDENCY_PRIORITY`; unset or 0:
/// none set, as before). Over budget (12.9 of 11.0 GB in a 72-minute play)
/// the system moves allocations of its own choosing to the PC's memory, render
/// targets as readily as textures nobody looked at for minutes; each move
/// costs the frame, and what moved is read over the bus and held in the PC's
/// memory as "GPU shared". With `1` the copies the host renders to or writes
/// (render targets, depth, unordered access) and the card copies of title
/// buffers are marked high; with `2` the blocks textures the title fills are
/// cut from are also marked low, so they go first. Only a hint to the system:
/// nothing is freed, made or refused here.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Keep {
    High,
    Low,
}

fn priority_mode_of(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

/// `VICTORY_RESIDENCY_PRIORITY`: 0 (default), 1 or 2 ([`Keep`]).
pub(crate) fn priority_mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = priority_mode_of(std::env::var("VICTORY_RESIDENCY_PRIORITY").ok().as_deref());
        if mode != 0 {
            tracing::info!(
                mode,
                "residency priorities (VICTORY_RESIDENCY_PRIORITY): host-written textures and card copies high; texture blocks low with 2"
            );
        }
        mode
    })
}

/// The priority of a host texture made with host resource flags `flags`
/// (1 render target, 2 depth, 4 unordered access): high for one the host
/// writes, none for one the title fills.
pub(crate) fn texture_keep(flags: u32, mode: u8) -> Option<Keep> {
    (mode >= 1 && flags & 7 != 0).then_some(Keep::High)
}

/// The priority of a card copy of a title buffer.
pub(crate) fn card_copy_keep(mode: u8) -> Option<Keep> {
    (mode >= 1).then_some(Keep::High)
}

/// The priority of a block textures the title fills are cut from.
pub(crate) fn texture_block_keep(mode: u8) -> Option<Keep> {
    (mode >= 2).then_some(Keep::Low)
}

/// Marked so far: high, low, refused by the system.
static PRIORITIES: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// Gives `object` (a resource or heap) the priority `keep`; said on the 1st,
/// 2nd, 4th.. time.
pub(crate) fn prioritize<T: windows::core::Interface>(
    device: &windows::Win32::Graphics::Direct3D12::ID3D12Device,
    object: &T,
    keep: Keep,
) {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESIDENCY_PRIORITY_HIGH, D3D12_RESIDENCY_PRIORITY_LOW, ID3D12Device1, ID3D12Pageable,
    };
    use windows::core::Interface as _;
    let (Ok(device), Ok(pageable)) = (device.cast::<ID3D12Device1>(), object.cast::<ID3D12Pageable>()) else {
        PRIORITIES[2].fetch_add(1, Ordering::Relaxed);
        return;
    };
    let (priority, which) = match keep {
        Keep::High => (D3D12_RESIDENCY_PRIORITY_HIGH, 0),
        Keep::Low => (D3D12_RESIDENCY_PRIORITY_LOW, 1),
    };
    let objects = [Some(pageable)];
    // SAFETY: one live pageable object and one priority, as counted.
    let set = unsafe { device.SetResidencyPriority(1, objects.as_ptr(), &priority) };
    let which = if set.is_ok() { which } else { 2 };
    let n = PRIORITIES[which].fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        tracing::info!(
            high = PRIORITIES[0].load(Ordering::Relaxed),
            low = PRIORITIES[1].load(Ordering::Relaxed),
            refused = PRIORITIES[2].load(Ordering::Relaxed),
            "residency priorities set so far (VICTORY_RESIDENCY_PRIORITY)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn residency_priorities_mark_host_written_copies_high_and_blocks_low_only_when_asked() {
        assert_eq!(priority_mode_of(None), 0);
        assert_eq!(priority_mode_of(Some("0")), 0);
        assert_eq!(priority_mode_of(Some(" 1 ")), 1);
        assert_eq!(priority_mode_of(Some("2")), 2);
        assert_eq!(priority_mode_of(Some("yes")), 0);
        // Off: nothing marked.
        for flags in [0, 1, 2, 4, 7, 8] {
            assert_eq!(texture_keep(flags, 0), None);
        }
        assert_eq!(card_copy_keep(0), None);
        assert_eq!(texture_block_keep(0), None);
        // Render target, depth, unordered access: high; filled (or denied
        // shader access alone): none.
        for mode in [1, 2] {
            assert_eq!(texture_keep(1, mode), Some(Keep::High));
            assert_eq!(texture_keep(2, mode), Some(Keep::High));
            assert_eq!(texture_keep(4, mode), Some(Keep::High));
            assert_eq!(texture_keep(2 | 8, mode), Some(Keep::High));
            assert_eq!(texture_keep(0, mode), None);
            assert_eq!(texture_keep(8, mode), None);
            assert_eq!(card_copy_keep(mode), Some(Keep::High));
        }
        assert_eq!(texture_block_keep(1), None);
        assert_eq!(texture_block_keep(2), Some(Keep::Low));
    }

    #[test]
    fn bake_and_lookahead_leave_room_for_live_game_allocations() {
        for (commit, bake, lookahead, growth) in [
            (128 * MIB, false, false, false),
            (256 * MIB, true, false, false),
            (512 * MIB, true, true, false),
            (768 * MIB, true, true, false),
            (1024 * MIB, true, true, true),
        ] {
            assert_eq!(has_upload_reserve(commit, true), bake);
            assert_eq!(has_upload_reserve(commit, false), lookahead);
            assert_eq!(has_growth_reserve(commit, false), growth);
        }
    }

    #[test]
    fn either_constraint_enters_pressure_and_both_must_recover() {
        assert!(next_pressure(false, 12 * GIB, 4 * GIB));
        assert!(next_pressure(false, 3 * GIB, 16 * GIB));
        assert!(next_pressure(true, 4 * GIB, 7 * GIB));
        assert!(next_pressure(true, 6 * GIB, 5 * GIB));
        assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
        assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
    }

    #[test]
    fn host_16gib_uses_tighter_pressure_thresholds() {
        let total = 16 * GIB;
        // Normal 16 GiB cutscene operating point (~900 MiB phys, ~1.5 GiB commit): NOT pressured.
        assert!(!next_pressure_for(false, total, 900 * MIB, 1536 * MIB));
        // Enters pressure at <= 512 MiB phys or <= 1 GiB commit.
        assert!(next_pressure_for(false, total, 512 * MIB, 2 * GIB));
        assert!(next_pressure_for(false, total, 1536 * MIB, 1024 * MIB));
        // Stays pressured until >= 1024 MiB phys AND >= 1536 MiB commit.
        assert!(next_pressure_for(true, total, 768 * MIB, 2 * GIB));
        assert!(next_pressure_for(true, total, 1536 * MIB, 1280 * MIB));
        assert!(!next_pressure_for(true, total, 1024 * MIB, 1536 * MIB));
        // Staging growth on 16 GiB allows 768 MiB commit floor.
        assert!(!has_growth_reserve_for(512 * MIB, false, true));
        assert!(has_growth_reserve_for(768 * MIB, false, true));
    }

    #[test]
    fn prefetch_respects_existing_budgets_and_resumes_after_recovery() {
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, true, GIB - 1), 512 << 20);
        assert_eq!(prefetch_limit(512 << 20, false, false, false, 2 * GIB), 512 << 20);
        assert_eq!(prefetch_limit(0, true, true, false, 0), 0);
        assert_eq!(prefetch_limit(8 << 20, true, true, false, 0), 8 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, false, false, 0), 64 << 20);
        assert_eq!(prefetch_limit(512 << 20, true, true, false, 0), 16 << 20);
        assert_eq!(prefetch_limit(192 << 20, false, false, false, 0), 192 << 20);
    }

    #[test]
    fn host_texture_idle_follows_host_commit_not_only_the_card() {
        assert_eq!(host_texture_idle_for(20 * GIB, 64 * GIB), None);
        assert_eq!(host_texture_idle_for(16 * GIB, 64 * GIB), None);
        assert_eq!(host_texture_idle_for(15 * GIB, 64 * GIB), Some(5_000));
        assert_eq!(host_texture_idle_for(8 * GIB, 64 * GIB), Some(5_000));
        assert_eq!(host_texture_idle_for(7 * GIB, 64 * GIB), Some(5_000));
        assert_eq!(host_texture_idle_for(GIB, 16 * GIB), Some(5_000));
        assert_eq!(host_texture_idle_for(9 * GIB, 32 * GIB), None);
        assert_eq!(host_texture_idle_for(7 * GIB, 32 * GIB), Some(5_000));
        assert_eq!(host_texture_idle_for(GIB, 0), None);
    }
}
