//! The `bobcat` CLI with a memory probe: a counting global allocator over
//! `std::alloc::System`, and the process footprint, its peak, CPU time and
//! instruction and cycle counts the OS reports, passed to
//! `bobcat_cli::cli::run_measured`, which prints a reading at each point of
//! the run and on `show memory`.

#![allow(
    unsafe_code,
    reason = "measurement program: a counting global allocator and OS process queries"
)]
#![warn(clippy::undocumented_unsafe_blocks)]

use std::alloc::{GlobalAlloc, Layout, System};
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
#[cfg(target_os = "macos")]
use std::time::Duration;

use bobcat_cli::cli::MemoryReading;

#[derive(Debug)]
struct CountingAllocator;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);

fn grew(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

fn shrank(bytes: usize) {
    LIVE.fetch_sub(bytes, Ordering::Relaxed);
}

// SAFETY: every method forwards to `System` with the caller's arguments
// unchanged and returns its result unchanged, so `System`'s guarantees hold;
// the counters are atomics and never affect what is returned.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract for `layout`.
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            grew(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract for `layout`.
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            grew(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the caller passes a block this allocator returned, which
        // `System` allocated, with the layout it was allocated with.
        unsafe { System.dealloc(pointer, layout) };
        shrank(layout.size());
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller passes a block `System` allocated with `layout`
        // and a `new_size` valid for that layout's alignment.
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
            if new_size >= layout.size() {
                grew(new_size - layout.size());
            } else {
                shrank(layout.size() - new_size);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

fn read_memory() -> MemoryReading {
    let allocations = ALLOCATIONS.swap(0, Ordering::Relaxed);
    let heap_live_bytes = LIVE.load(Ordering::Relaxed);
    let heap_peak_bytes = PEAK.load(Ordering::Relaxed).max(heap_live_bytes);
    let process = process_reading();
    PEAK.store(LIVE.load(Ordering::Relaxed), Ordering::Relaxed);
    MemoryReading {
        heap_live_bytes,
        heap_peak_bytes,
        allocations,
        ..process
    }
}

#[cfg(target_os = "macos")]
fn process_reading() -> MemoryReading {
    let Some(info) = rusage() else {
        return MemoryReading::default();
    };
    let counted = |count: u64| Some(count).filter(|&count| count > 0);
    MemoryReading {
        footprint_bytes: Some(info.ri_phys_footprint),
        footprint_peak_bytes: Some(info.ri_lifetime_max_phys_footprint),
        cpu_time: Some(mach_ticks(
            info.ri_user_time.saturating_add(info.ri_system_time),
        )),
        instructions: counted(info.ri_instructions),
        cycles: counted(info.ri_cycles),
        ..MemoryReading::default()
    }
}

#[cfg(target_os = "macos")]
fn rusage() -> Option<libc::rusage_info_v4> {
    let pid = libc::c_int::try_from(std::process::id()).ok()?;
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v4>::uninit();
    // SAFETY: `info` is writable storage of the size and alignment of
    // `rusage_info_v4`, which is what `proc_pid_rusage` writes for
    // `RUSAGE_INFO_V4`; the pointer is not kept past the call.
    let status =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, info.as_mut_ptr().cast()) };
    if status != 0 {
        return None;
    }
    // SAFETY: `proc_pid_rusage` returned 0, so it filled the whole struct.
    Some(unsafe { info.assume_init() })
}

#[cfg(target_os = "macos")]
#[expect(
    deprecated,
    reason = "libc points its mach timebase items at the `mach2` crate, which this workspace \
              does not depend on"
)]
fn mach_ticks(ticks: u64) -> Duration {
    static TIMEBASE: OnceLock<(u32, u32)> = OnceLock::new();
    let &(numer, denom) = TIMEBASE.get_or_init(|| {
        let mut timebase = libc::mach_timebase_info { numer: 0, denom: 0 };
        // SAFETY: `timebase` is a writable `mach_timebase_info` that
        // `mach_timebase_info` fills; the pointer is not kept past the call.
        let status = unsafe { libc::mach_timebase_info(&raw mut timebase) };
        if status == 0 && timebase.numer != 0 && timebase.denom != 0 {
            (timebase.numer, timebase.denom)
        } else {
            (1, 1)
        }
    });
    let nanos = u128::from(ticks) * u128::from(numer) / u128::from(denom);
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

#[cfg(target_os = "linux")]
fn process_reading() -> MemoryReading {
    MemoryReading {
        footprint_bytes: footprint_bytes(),
        ..MemoryReading::default()
    }
}

#[cfg(target_os = "linux")]
fn footprint_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let kilobytes = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))?
        .trim()
        .strip_suffix("kB")?
        .trim()
        .parse::<u64>()
        .ok()?;
    kilobytes.checked_mul(1024)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn process_reading() -> MemoryReading {
    MemoryReading::default()
}

fn main() {
    if let Err(error) = bobcat_cli::cli::run_measured(std::env::args_os().skip(1), read_memory) {
        eprintln!("bobcat: {error}");
        if error.is_argument_error() {
            eprintln!();
            eprintln!("{}", bobcat_cli::cli::USAGE);
        }
        std::process::exit(error.exit_code());
    }
}
