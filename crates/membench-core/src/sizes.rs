//! Buffer sizing (PLAN.md "Buffer sizing", rule 3, rule 6).
//!
//! The whole point of this module is that a "cache" number is only a cache
//! number if the buffer really stayed in that cache. Two rules drive it:
//!
//! * **Half a cache, not all of it.** A buffer that exactly fills an L2 spends
//!   half its time on replacement traffic, so each thread gets half the level it
//!   is meant to measure (`0.5 × size` for L1d and L2).
//! * **Per thread, not per process.** With SMT, two threads share one L1d, so the
//!   budget is split by the threads that actually share the level: L1/L2 by the
//!   threads on that core (we avoid that by using one thread per physical core),
//!   L3 by every core in the L3 domain.
//! * **The footprint is the buffers, not the buffer.** A copy cell walks a
//!   source and a destination, and the cache cannot tell them apart, so a copy
//!   thread gets half the window per buffer and the PAIR is what has to fit.
//!   Sizing each buffer at the single-buffer window put twice the working set
//!   through the level the cell claims to measure: on a 16 MiB L3 that is 24 MiB
//!   streamed through 16 MiB, which is not a small L3 number but a DRAM number
//!   wearing an L3 label (measured: 75 GB/s against 305 GB/s for the write next
//!   to it, on the machine the README's grid came from).
//!
//! Every plan carries the arithmetic that produced it (`derivation`) plus a
//! note whenever the buffer is bigger than the level it targets, so a cell can
//! never be read as something it is not.

use crate::result::{CacheInfo, Level, Settings, SystemInfo};
use crate::{Error, Result};

/// Smallest usable bandwidth buffer per thread. Below this the timed region is
/// loop overhead, not memory.
pub const MIN_BANDWIDTH_BYTES: usize = 1024;

/// Latency chains need one pointer per cache line; this is the floor for the
/// whole chain (PLAN.md: at least one page so the TLB is at least exercised).
pub const MIN_LATENCY_BYTES: usize = 4096;

/// The memory-sized target, before it is split between threads.
pub const MIN_MEMORY_TOTAL_BYTES: usize = 1024 * 1024 * 1024;

/// How many times the whole L3 a memory-level working set has to be before its
/// figure may be called a memory figure (PLAN.md rule 3, and the threshold
/// `oversized_note` has always warned with).
///
/// It is also the floor for the latency chase, which needs it on its own: the
/// chase runs on one core, so it has no sibling threads whose footprint could
/// push the aggregate past the L3. A per-thread size planned for sixteen
/// bandwidth threads is then sixteen times too small for it, which on a chip
/// with a big L3 lands the chase *at* the cache and reports cache hits as DRAM
/// latency. See [`latency_chase`].
pub const MIN_MEMORY_L3_MULTIPLE: u64 = 4;

/// Multiple of the page size every buffer is rounded down to.
pub const ROUND_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellPlan {
    pub level: Level,
    pub threads: usize,
    pub cpus: Vec<usize>,
    pub bytes_per_thread: usize,
    /// What the single-threaded latency cell chases. Equal to `bytes_per_thread`
    /// for the cache levels — a cache number has to come from that cache — and
    /// larger for the memory row, where the chase has to clear the whole L3 by
    /// itself. See [`latency_chase`].
    pub latency_bytes_per_thread: usize,
    /// 2 for copy operations (source and destination), 1 otherwise.
    pub buffers_per_thread: usize,
    pub total_bytes: usize,
    /// The cache size this level was derived from, when known.
    pub cache_bytes: Option<u64>,
    /// Human arithmetic, printed in the detail view: "0.5 × 32K L1d = 16K".
    pub derivation: String,
    /// Set whenever the buffer does not fit the level it is meant to measure.
    pub note: Option<String>,
}

impl CellPlan {
    pub fn bytes_per_trial(&self) -> usize {
        self.bytes_per_thread.saturating_mul(self.threads)
    }
}

/// Size every requested level.
pub fn plan(sys: &SystemInfo, settings: &Settings) -> Result<Vec<CellPlan>> {
    let mut out = Vec::new();
    for level in Level::ALL {
        if !settings.levels.is_empty() && !settings.levels.contains(&level) {
            continue;
        }
        out.push(for_level_buffers(sys, settings, level, 1)?);
    }
    Ok(out)
}

/// Size one level for a cell that uses a single buffer per thread.
pub fn for_level(sys: &SystemInfo, settings: &Settings, level: Level) -> Result<CellPlan> {
    for_level_buffers(sys, settings, level, 1)
}

/// Size one level for a cell that uses `buffers` buffers per thread. A copy cell
/// passes 2, because the thing the cache has to hold is the pair.
///
/// The level planners divide the window by `buffers`; they do not halve an
/// answer afterwards, because the floor and the thread count are arithmetic on
/// the footprint and have to be settled before it is split up. Halving at the
/// end would put the floor back where it was and leave the pair exactly as
/// far out of cache as it was.
pub fn for_level_buffers(
    sys: &SystemInfo,
    settings: &Settings,
    level: Level,
    buffers: usize,
) -> Result<CellPlan> {
    let buffers = buffers.max(1);
    let page = sys.os.page_size_bytes.max(1);
    // `None` means "as many as this level can use": one thread per physical core
    // for the cache levels, every logical CPU for DRAM.
    let requested_threads = settings.threads.unwrap_or_else(|| match level {
        Level::Memory => sys.topology.all_cpus.len().max(1),
        _ => core_cpus(sys).len().max(1),
    });
    let requested_threads = requested_threads.max(1);

    let (threads, cpus, cache_bytes, bytes, derivation) = match level {
        Level::L1 => l1(sys, requested_threads, buffers)?,
        Level::L2 => l2(sys, requested_threads, buffers)?,
        Level::L3 => l3(sys, requested_threads, buffers)?,
        // The memory row is the one level with no residency claim to keep: it is
        // sized to clear the whole L3 several times over, so doubling its buffers
        // buys nothing except resident memory, and `buffers` is not passed in.
        Level::Memory => memory(sys, settings, requested_threads)?,
    };

    if threads == 0 {
        return Err(Error::Unsizeable {
            level,
            why: "no usable CPUs".to_string(),
        });
    }

    let bytes = clamp_bytes(bytes, MIN_BANDWIDTH_BYTES, page);
    let mut note = oversized_note(sys, level, bytes, threads, buffers);

    // A chase is one chain on one core: it wants the level's whole per-thread
    // window, not one of a copy cell's two buffers. The footprint this level was
    // planned across does not carry over to it — size the chase against the L3 it
    // has to escape, and say so when the machine is too small to allow that.
    let chase_span = if level == Level::Memory {
        bytes
    } else {
        bytes.saturating_mul(buffers)
    };
    let (latency_bytes, chase_note) = latency_chase(level, cache_bytes, chase_span);
    let latency_bytes = clamp_bytes(latency_bytes, MIN_LATENCY_BYTES, page);
    if let Some(chase) = chase_note {
        note = Some(match note {
            Some(mut existing) => {
                existing.push_str(&format!("; {chase}"));
                existing
            }
            None => chase,
        });
    }
    let mut derivation = derivation;
    if level == Level::Memory && buffers > 1 {
        derivation.push_str(&format!(
            "; a copy cell uses {buffers} buffers of this size ({}) and the row's claim does not              depend on fitting anywhere",
            crate::sysinfo::human_bytes((bytes as u64) * buffers as u64)
        ));
    }
    if level == Level::Memory && latency_bytes != bytes {
        derivation.push_str(&format!(
            "; the one-thread latency chase uses {}",
            crate::sysinfo::human_bytes(latency_bytes as u64)
        ));
    }

    Ok(CellPlan {
        level,
        threads,
        cpus,
        bytes_per_thread: bytes,
        latency_bytes_per_thread: latency_bytes,
        buffers_per_thread: buffers,
        total_bytes: bytes.saturating_mul(threads).saturating_mul(buffers),
        cache_bytes,
        derivation,
        note,
    })
}

/// What one level planner decides: bytes per thread, the CPUs to run on, the
/// cache size it was sized against (`None` for the memory row), the thread
/// count, and the note that tells the user how the size was arrived at.
type Planned = (usize, Vec<usize>, Option<u64>, usize, String);

fn l1(sys: &SystemInfo, requested: usize, buffers: usize) -> Result<Planned> {
    let l1d = data_cache_size(sys, Level::L1)?;
    let cores = core_cpus(sys);
    if cores.is_empty() {
        return Err(Error::Unsizeable {
            level: Level::L1,
            why: "no CPU list".to_string(),
        });
    }
    // One thread per physical core: two SMT siblings in one 32 KiB L1d both
    // measure something else.
    let threads = requested.min(cores.len());
    let cpus = cores[..threads].to_vec();
    // The window is per thread and per cell; a copy cell spends it twice over.
    let window = half(l1d) as usize;
    let bytes = (window / buffers).max(MIN_BANDWIDTH_BYTES);
    let derivation = if buffers == 1 {
        format!(
            "0.5 × {} L1d per core = {} per thread, {threads} thread(s) on {}/{} physical cores",
            crate::sysinfo::human_bytes(l1d),
            crate::sysinfo::human_bytes(bytes as u64),
            threads,
            cores.len()
        )
    } else {
        format!(
            "0.5 × {} L1d per core = {} per thread, split over {buffers} buffers because a copy              cell has a source and a destination: {} each, {} together, the same window, \
             {threads} thread(s) on {}/{} physical cores",
            crate::sysinfo::human_bytes(l1d),
            crate::sysinfo::human_bytes(window as u64),
            crate::sysinfo::human_bytes(bytes as u64),
            crate::sysinfo::human_bytes((bytes * buffers) as u64),
            threads,
            cores.len()
        )
    };
    Ok((threads, cpus, Some(l1d), bytes, derivation))
}

fn l2(sys: &SystemInfo, requested: usize, buffers: usize) -> Result<Planned> {
    let l2 = data_cache_size(sys, Level::L2)?;
    let cores = core_cpus(sys);
    if cores.is_empty() {
        return Err(Error::Unsizeable {
            level: Level::L2,
            why: "no CPU list".to_string(),
        });
    }
    let threads = requested.min(cores.len());
    let cpus = cores[..threads].to_vec();
    let window = half(l2) as usize;
    let bytes = (window / buffers).max(MIN_BANDWIDTH_BYTES);
    let derivation = if buffers == 1 {
        format!(
            "0.5 × {} L2 = {} per thread, {threads} thread(s)",
            crate::sysinfo::human_bytes(l2),
            crate::sysinfo::human_bytes(bytes as u64)
        )
    } else {
        format!(
            "0.5 × {} L2 = {} per thread, split over {buffers} buffers because a copy cell has a              source and a destination: {} each, {} together, the same window, {threads} thread(s)",
            crate::sysinfo::human_bytes(l2),
            crate::sysinfo::human_bytes(window as u64),
            crate::sysinfo::human_bytes(bytes as u64),
            crate::sysinfo::human_bytes((bytes * buffers) as u64)
        )
    };
    Ok((threads, cpus, Some(l2), bytes, derivation))
}

/// L3 needs a range, not a fraction: big enough to spill out of every L2 on the
/// way through, small enough to stay inside the share of L3 this thread gets.
fn l3(sys: &SystemInfo, requested: usize, buffers: usize) -> Result<Planned> {
    let l3_bytes = data_cache_size(sys, Level::L3)?;
    // The floor under a thread's footprint is two L2s. On a machine that reports
    // no L2 the only number available is an eighth of L3, which is a convention
    // and not a measurement, and it is not harmless: a too-small floor lets the
    // thread-shrink loop keep threads it would otherwise have dropped. So the
    // guess is carried forward and named in the derivation rather than being
    // quietly used as if it had been read from firmware.
    let l2_reported = data_cache(sys, 2).is_some();
    let l2_bytes = data_cache(sys, 2).unwrap_or(l3_bytes / 8);
    let domains = &sys.caches.l3_domains;

    // Work inside the smallest L3 domain so the arithmetic holds on a chip with
    // unequal CCs, and stay inside one domain so the number is not cross-domain.
    let domain = domains
        .iter()
        .min_by_key(|d| (d.size_bytes.unwrap_or(l3_bytes), d.cpus.len()))
        .cloned()
        .unwrap_or_else(|| crate::result::L3Domain {
            id: 0,
            cpus: core_cpus(sys),
            size_bytes: Some(l3_bytes),
        });
    let domain_size = domain.size_bytes.unwrap_or(l3_bytes);
    let cores_in_domain: Vec<usize> = {
        let cores = core_cpus(sys);
        let mut v: Vec<usize> = cores
            .iter()
            .filter(|cpu| domain.cpus.contains(cpu))
            .copied()
            .collect();
        if v.is_empty() {
            v = cores;
        }
        v
    };

    // Everything below is arithmetic on the FOOTPRINT: what one thread occupies,
    // counting every buffer its cell walks. A copy thread walks a source and a
    // destination, so its footprint is two buffers, and the division into
    // per-buffer sizes happens on the way out. Sizing one buffer at the whole
    // window — which is what this function did — put twice the working set
    // through the cache the cell claims to measure: 24 MiB streamed through a
    // 16 MiB L3, reported as an L3 copy figure when it was a memory figure.
    let window = ((domain_size as usize) * 3 / 4).max(MIN_BANDWIDTH_BYTES * buffers);
    // Two L2s of footprint, not of buffer: a thread's working set has to be too
    // big for its own L2 or the cell is an L2 number, and two buffers of one L2
    // each still fit in L2 together. Splitting the floor per buffer would double
    // it for copy cells for no reason, and shed threads to pay for it.
    let floor = ((l2_bytes as usize) * 2).max(MIN_BANDWIDTH_BYTES * buffers);

    let mut threads = requested.min(cores_in_domain.len()).max(1);
    let mut footprint: usize;
    loop {
        footprint = window / threads;
        if footprint >= floor || threads == 1 {
            break;
        }
        // Shed the thread and give its share back to the others. The loop used
        // to stop at "footprint is at least one L2" and then let the floor lift
        // the answer to two, so on a part with little L3 per core the declared
        // window was exceeded by however much the floor needed and nothing said
        // so: the loop and the floor have to be argued about the same number.
        threads -= 1;
    }

    let mut note_reason = None;
    if footprint < floor {
        // One thread still cannot fit a window that also clears the floor. Say
        // which of the two gave way rather than printing a number that quietly
        // means something else.
        note_reason = Some(format!(
            "one thread cannot get a footprint that both fits the 0.75 × {} window and clears the              2 × {} L2 floor; using the floor ({}), so this cell walks more of its L3 than the              window allows",
            crate::sysinfo::human_bytes(domain_size),
            crate::sysinfo::human_bytes(l2_bytes),
            crate::sysinfo::human_bytes(floor as u64)
        ));
        footprint = floor;
    }
    if footprint > domain_size as usize {
        note_reason = Some(format!(
            "even one thread cannot get a share of L3 that fits; using {} which is larger than              the {} domain",
            crate::sysinfo::human_bytes(footprint as u64),
            crate::sysinfo::human_bytes(domain_size)
        ));
        footprint = domain_size as usize;
    }

    let bytes = (footprint / buffers).max(MIN_BANDWIDTH_BYTES);
    let cpus = cores_in_domain[..threads.min(cores_in_domain.len())].to_vec();
    let split = if buffers == 1 {
        String::new()
    } else {
        format!(
            ", split over {buffers} buffer(s) because a copy cell has a source and a destination:              {} each, {} together",
            crate::sysinfo::human_bytes(bytes as u64),
            crate::sysinfo::human_bytes((bytes * buffers) as u64)
        )
    };
    let derivation = format!(
        "0.75 × {} L3 ÷ {threads} core(s) in L3 domain {} = {} per thread{split} (floor 2 × {} L2 = {})",
        crate::sysinfo::human_bytes(domain_size),
        domain.id,
        crate::sysinfo::human_bytes(footprint as u64),
        crate::sysinfo::human_bytes(l2_bytes),
        crate::sysinfo::human_bytes(floor as u64)
    );
    // The one place in this file where a number can arrive without being
    // measured, so it is the place that has to say so.
    let derivation = if l2_reported {
        derivation
    } else {
        format!("{derivation} · L2 size not reported here, so the floor assumed an eighth of L3")
    };
    if let Some(why) = note_reason {
        return Ok((
            threads.max(1),
            cpus,
            Some(l3_bytes),
            bytes,
            format!("{derivation}; {why}"),
        ));
    }
    Ok((threads.max(1), cpus, Some(l3_bytes), bytes, derivation))
}

fn memory(sys: &SystemInfo, settings: &Settings, requested: usize) -> Result<Planned> {
    let total_l3 = sys
        .caches
        .data_level(3)
        .and_then(|c| c.total_bytes)
        .unwrap_or(0);
    let mut target = (MIN_MEMORY_TOTAL_BYTES as u64).max(16 * (total_l3 + 1));

    // Never ask for more than half of what the machine has free; a run that
    // starts swapping measures the swap device.
    let available = crate::sysinfo::available_ram_bytes().unwrap_or(u64::MAX / 4);
    let cap = (available / 2).max(MIN_BANDWIDTH_BYTES as u64 * 2);
    let mut clamped = false;
    if target > cap {
        target = cap;
        clamped = true;
    }

    // Memory bandwidth scales with memory channels, not cores: use every logical
    // CPU, which is what STREAM does.
    let cpus = sys.topology.all_cpus.clone();
    let threads = requested.min(cpus.len().max(1));
    let bytes = (target as usize / threads.max(1)).max(MIN_BANDWIDTH_BYTES);

    let mut derivation = format!(
        "max(1 GiB, 16 × {} total L3) ÷ {threads} logical CPU(s) = {} per thread",
        if total_l3 == 0 {
            "unknown".to_string()
        } else {
            crate::sysinfo::human_bytes(total_l3)
        },
        crate::sysinfo::human_bytes(bytes as u64)
    );
    if clamped {
        derivation.push_str(&format!(
            "; clamped to half of the {} RAM available to avoid swapping",
            crate::sysinfo::human_bytes(available)
        ));
    }
    if settings.copy_counts_both {
        derivation.push_str(" (copy counts both buffers)");
    }
    Ok((threads, cpus, Some(total_l3), bytes, derivation))
}

/// Size the chase for the latency cell, which runs on one core.
///
/// The cache levels keep the buffer the bandwidth cells use: a cache number has
/// to come from inside that cache, so widening the chase would measure something
/// else. The memory row cannot keep it, because [`memory`] divides its target by
/// the threads that run the bandwidth cells and the chase has none of them. On
/// the machine this was found on — 96 MB of L3, 16 logical CPUs — that division
/// left the chase at exactly the size of the L3, and the cell reported 21.8 ns of
/// "DRAM" latency where the same binary measured 71.6 ns one size step up.
///
/// So the memory chase is floored at [`MIN_MEMORY_L3_MULTIPLE`] × total L3,
/// under the same ceiling as the bandwidth row: never more than half of what is
/// free, or the chase measures the swap device. If the ceiling bites, the note
/// says the number may still be cache-resident rather than printing it quietly.
fn latency_chase(
    level: Level,
    cache_bytes: Option<u64>,
    bytes_per_thread: usize,
) -> (usize, Option<String>) {
    if level != Level::Memory {
        return (bytes_per_thread, None);
    }
    let Some(total_l3) = cache_bytes.filter(|l3| *l3 > 0) else {
        return (bytes_per_thread, None);
    };
    let need = total_l3.saturating_mul(MIN_MEMORY_L3_MULTIPLE);
    let want = (bytes_per_thread as u64).max(need);

    let available = crate::sysinfo::available_ram_bytes().unwrap_or(u64::MAX / 4);
    let cap = (available / 2).max(MIN_BANDWIDTH_BYTES as u64 * 2);
    let got = want.min(cap);

    let note = if got < need {
        Some(format!(
            "the latency chase is only {}, under {} × total L3 ({}), because only {} RAM is \
             free: this cell may still be partly cache-resident",
            crate::sysinfo::human_bytes(got),
            MIN_MEMORY_L3_MULTIPLE,
            crate::sysinfo::human_bytes(need),
            crate::sysinfo::human_bytes(available)
        ))
    } else {
        None
    };
    (got as usize, note)
}

/// The data cache for a level: L1d specifically, then unified, then anything.
/// Sizing input with the two failure modes kept apart: no such level, or a
/// level whose size this machine does not report. See `Error::CacheSizeUnknown`.
fn data_cache_size(sys: &SystemInfo, level: Level) -> Result<u64> {
    let n = match level {
        Level::L1 => 1u8,
        Level::L2 => 2,
        Level::L3 => 3,
        Level::Memory => return Err(Error::MissingCache(level)),
    };
    if let Some(bytes) = data_cache(sys, n) {
        return Ok(bytes);
    }
    if sys
        .caches
        .levels
        .iter()
        .any(|c| c.level == n && c.size_bytes.is_none())
    {
        return Err(Error::CacheSizeUnknown(level));
    }
    Err(Error::MissingCache(level))
}

fn data_cache(sys: &SystemInfo, level: u8) -> Option<u64> {
    let c: &CacheInfo = &sys.caches;
    c.data_level(level).and_then(|c| c.size_bytes).or_else(|| {
        c.levels
            .iter()
            .find(|c| c.level == level)
            .and_then(|c| c.size_bytes)
    })
}

/// Physical-core representatives, fastest first, so thread 0 lands on a P-core.
fn core_cpus(sys: &SystemInfo) -> Vec<usize> {
    crate::sysinfo::topology::core_order(sys)
}

fn half(bytes: u64) -> u64 {
    (bytes / 2).max(MIN_BANDWIDTH_BYTES as u64)
}

/// Round down to the page size, floor at `min`.
fn clamp_bytes(bytes: usize, min: usize, page: usize) -> usize {
    let page = page.max(1);
    let rounded = bytes / page * page;
    rounded.max(min)
}

/// PLAN.md rule 3: a per-cell note whenever the buffer exceeds a cache.
fn oversized_note(
    sys: &SystemInfo,
    level: Level,
    bytes_per_thread: usize,
    threads: usize,
    buffers: usize,
) -> Option<String> {
    // What a thread really occupies in the level it is being measured in: every
    // buffer its cell walks, not just the first one. `CellPlan` knows this
    // (`buffers_per_thread`), and the note has to use the same number or the
    // sizing and the disclaimer disagree — which is how a copy cell came to be
    // reported as an L3 figure while streaming twice the L3 through it.
    let per_thread = (bytes_per_thread * buffers) as u64;
    let aggregate = per_thread * threads as u64;
    match level {
        Level::L1 => {
            let l1d = data_cache(sys, 1)?;
            if per_thread > l1d {
                Some(format!(
                    "one thread's {} buffers come to {} > its {} L1d, so this cell is L2-bound",
                    buffers,
                    crate::sysinfo::human_bytes(per_thread),
                    crate::sysinfo::human_bytes(l1d)
                ))
            } else {
                None
            }
        }
        Level::L2 => {
            let l2 = data_cache(sys, 2)?;
            if per_thread > l2 {
                Some(format!(
                    "one thread's {} buffers come to {} > its {} L2, so this cell is L3-bound",
                    buffers,
                    crate::sysinfo::human_bytes(per_thread),
                    crate::sysinfo::human_bytes(l2)
                ))
            } else {
                let l1d = data_cache(sys, 1).unwrap_or(0);
                if per_thread > l1d {
                    Some(format!(
                        "working set is {}× L1d, so it is L2-resident as intended",
                        ratio(per_thread, l1d)
                    ))
                } else {
                    None
                }
            }
        }
        Level::L3 => {
            // Compared against the whole L3, as it always has been. On a chip with
            // more than one L3 domain the threads of one cell share a single
            // domain, so this can understate the crowding; the domain arithmetic in
            // `l3` is what decides the size, and this note is the last-resort
            // "it does not fit anywhere" warning.
            let l3 = data_cache(sys, 3)?;
            if aggregate > l3 {
                // "Part of this cell is memory traffic" understated it: a
                // streaming working set 1.5 × the cache does not miss a third of
                // the time, it misses every time it reuses a line, because the
                // line was evicted just before the reuse.
                Some(format!(
                    "{threads} thread(s) × {buffers} buffer(s) of {} stream {} through a {} L3, so                      this cell is memory-bound rather than an L3 figure",
                    crate::sysinfo::human_bytes(bytes_per_thread as u64),
                    crate::sysinfo::human_bytes(aggregate),
                    crate::sysinfo::human_bytes(l3)
                ))
            } else {
                let l2 = data_cache(sys, 2).unwrap_or(0);
                if l2 > 0 && per_thread < 2 * l2 {
                    Some(format!(
                        "one thread's working set is under 2 × L2 ({}), so some lines may still be                          caught by L2",
                        crate::sysinfo::human_bytes(per_thread)
                    ))
                } else {
                    None
                }
            }
        }
        Level::Memory => {
            let l3 = data_cache(sys, 3).unwrap_or(0);
            let need = MIN_MEMORY_L3_MULTIPLE * l3;
            if l3 > 0 && aggregate < need {
                Some(format!(
                    "working set {} is under {} × total L3 ({}), so cache residency may inflate \
                     this number",
                    crate::sysinfo::human_bytes(aggregate),
                    MIN_MEMORY_L3_MULTIPLE,
                    crate::sysinfo::human_bytes(need)
                ))
            } else {
                None
            }
        }
    }
}

fn ratio(a: u64, b: u64) -> String {
    if b == 0 {
        "Unknown".to_string()
    } else {
        format!("{:.1}", a as f64 / b as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::result::*;

    /// A synthetic 8-core / 16-thread machine with Intel-style hybrid-free
    /// caches, so the sizing table is a fixed assertion instead of whatever the
    /// build host happens to be.
    pub fn fixture(
        l1d: u64,
        l2: u64,
        l3: u64,
        cores: usize,
        threads_per_core: usize,
    ) -> SystemInfo {
        let logical = cores * threads_per_core;
        let cores_list: Vec<usize> = (0..cores).collect();
        let all: Vec<usize> = (0..logical).collect();
        let cache = |level: u8, kind: CacheKind, size: u64, instances: usize| CacheLevel {
            level,
            kind,
            size_bytes: Some(size),
            line_bytes: Some(64),
            physical_line_bytes: Some(64),
            ways: Some(8),
            sets: Some(64),
            shared_cpus: vec![0],
            instances: Some(instances),
            total_bytes: Some(size * instances as u64),
            sizes_vary_between_cores: false,
        };
        SystemInfo {
            cpu: CpuInfo::default(),
            cores: (0..logical)
                .map(|cpu| CoreInfo {
                    cpu,
                    core_id: Some(cpu as u32 / threads_per_core as u32),
                    physical_core: Some(cpu / threads_per_core),
                    is_boot_core: cpu == 0,
                    siblings: (0..threads_per_core)
                        .map(|t| (cpu / threads_per_core) * threads_per_core + t)
                        .collect(),
                    thread_idx: Some((cpu % threads_per_core) as u32),
                    capacity: None,
                    cluster: None,
                    max_freq_khz: Some(4_000_000),
                    cur_freq_khz: None,
                    governor: Some("performance".to_string()),
                    energy_performance_preference: None,
                    hybrid_role: None,
                })
                .collect(),
            topology: Topology {
                logical_cpus: logical,
                physical_cores: cores,
                smt_enabled: threads_per_core > 1,
                core_cpus: cores_list,
                all_cpus: all,
                hybrid: false,
                numa_nodes: vec![NumaNode {
                    id: 0,
                    cpus: (0..logical).collect(),
                    total_ram_bytes: Some(16 * 1024 * 1024 * 1024),
                }],
                sockets: 1,
            },
            caches: CacheInfo {
                levels: vec![
                    cache(1, CacheKind::Data, l1d, cores),
                    cache(1, CacheKind::Instruction, l1d, cores),
                    cache(2, CacheKind::Unified, l2, cores),
                    cache(3, CacheKind::Unified, l3, 1),
                ],
                line_bytes: Some(64),
                l3_domains: vec![L3Domain {
                    id: 0,
                    cpus: (0..logical).collect(),
                    size_bytes: Some(l3),
                }],
            },
            memory: MemoryInfo::default(),
            os: OsInfo {
                kernel_release: Some("test".to_string()),
                hostname: Some("test".to_string()),
                page_size_bytes: 4096,
                membench_version: "test".to_string(),
                running_as_root: false,
                mlock_limit_bytes: None,
            },
            warnings: vec![],
        }
    }

    fn settings(threads: usize) -> Settings {
        Settings {
            threads: Some(threads),
            ..Settings::default()
        }
    }

    #[test]
    fn a_copy_pair_gets_the_same_window_as_a_single_buffer() {
        // The E5-2680 v2-shaped case this rule exists for: 25 MiB of L3 shared
        // by 10 cores. Each buffer used to be sized at the whole window, so the
        // pair walked 1.5 x L3 and the cell printed 13.8 GB/s of DRAM under the
        // heading "L3 Cache" - a flat 13.8 whether it ran on 1 thread or 10,
        // which is how it was pinned on capacity rather than on the kernel.
        let sys = fixture(32 * 1024, 256 * 1024, 25 * 1024 * 1024, 10, 2);
        let s = settings(10);
        let one = for_level(&sys, &s, Level::L3).unwrap();
        let two = for_level_buffers(&sys, &s, Level::L3, 2).unwrap();

        assert_eq!(two.buffers_per_thread, 2);
        assert_eq!(two.threads, one.threads, "the same row, the same cores");
        // It is the footprint that fits the window, so two buffers of half the
        // size, not two buffers of the full size.
        assert_eq!(
            two.bytes_per_thread * 2,
            one.bytes_per_thread,
            "each copy buffer was sized at the whole window: {}",
            two.derivation
        );
        let footprint = two.bytes_per_thread * 2 * two.threads;
        let window = 25 * 1024 * 1024 * 3 / 4;
        assert!(
            footprint <= window as usize,
            "{footprint} bytes streamed through a window of {window}: {}",
            two.derivation
        );
        assert!(
            two.derivation.contains("source and a destination"),
            "the derivation hides the pair: {}",
            two.derivation
        );
        assert!(
            two.note.is_none(),
            "a cell that fits needs no excuse: {:?}",
            two.note
        );
        // The latency chase is a single buffer and is not halved with it.
        assert_eq!(two.latency_bytes_per_thread, one.latency_bytes_per_thread);
    }

    #[test]
    fn copy_cells_at_l1_and_l2_still_fit_their_level() {
        let sys = fixture(32 * 1024, 512 * 1024, 16 * 1024 * 1024, 8, 2);
        let s = settings(8);
        let l1 = for_level_buffers(&sys, &s, Level::L1, 2).unwrap();
        assert_eq!(
            l1.bytes_per_thread * 2,
            16 * 1024,
            "half of L1d is the pair's window, not each buffer's"
        );
        assert!(l1.note.is_none(), "{:?}", l1.note);
        let l2 = for_level_buffers(&sys, &s, Level::L2, 2).unwrap();
        assert_eq!(l2.bytes_per_thread * 2, 256 * 1024);
    }

    #[test]
    fn the_thread_loop_sheds_to_the_floor_it_actually_enforces() {
        // 16 MiB of L3 across 8 cores with 2 MiB L2s: the window wants 1.5 MiB
        // per thread and the floor demands 4 MiB, so the loop has to shed down to
        // 3 threads (12 MiB / 4 MiB) rather than sitting at 6 and letting the
        // floor lift each thread to 4 MiB - 24 MiB through a 16 MiB cache, which
        // is what checking the loop against "1 x L2" while flooring at "2 x L2"
        // used to produce.
        let sys = fixture(48 * 1024, 2 * 1024 * 1024, 16 * 1024 * 1024, 8, 2);
        let plan = for_level(&sys, &settings(8), Level::L3).unwrap();
        assert_eq!(plan.threads, 3, "{}", plan.derivation);
        assert_eq!(plan.bytes_per_thread, 4 * 1024 * 1024);
        assert_eq!(
            plan.bytes_per_thread * plan.threads,
            16 * 1024 * 1024 * 3 / 4,
            "the window was not honoured: {}",
            plan.derivation
        );
        assert!(plan.note.is_none(), "{:?}", plan.note);
    }

    #[test]
    fn a_part_that_cannot_satisfy_window_and_floor_says_which_gave_way() {
        // 4 MiB L2s under an 8 MiB L3: no footprint both fits the 6 MiB window
        // and clears the 8 MiB floor, and that has to be a sentence, not a
        // silently wrong number.
        let sys = fixture(48 * 1024, 4 * 1024 * 1024, 8 * 1024 * 1024, 4, 2);
        let plan = for_level(&sys, &settings(4), Level::L3).unwrap();
        assert_eq!(plan.threads, 1, "one thread is the last stop");
        assert_eq!(plan.bytes_per_thread, 8 * 1024 * 1024, "the floor won");
        // This file puts "why the number is what it is" in the derivation and
        // reserves `note` for "the buffer is bigger than the level", so that is
        // where the concession has to be visible.
        assert!(
            plan.derivation.contains("cannot get a footprint"),
            "the plan chose the floor in silence: {}",
            plan.derivation
        );
    }

    #[test]
    fn the_memory_row_is_not_halved_and_says_what_the_pair_costs() {
        // The memory row makes no claim to fit anywhere, so halving it would buy
        // nothing but a smaller resident set. It still has to report that a copy
        // cell holds two of these.
        let sys = fixture(32 * 1024, 512 * 1024, 16 * 1024 * 1024, 8, 2);
        let s = settings(8);
        let one = for_level(&sys, &s, Level::Memory).unwrap();
        let two = for_level_buffers(&sys, &s, Level::Memory, 2).unwrap();
        assert_eq!(two.bytes_per_thread, one.bytes_per_thread);
        assert_eq!(two.buffers_per_thread, 2);
        assert_eq!(two.total_bytes, one.total_bytes * 2);
        assert!(two.derivation.contains("copy"), "{}", two.derivation);
    }

    #[test]
    fn sizing_table_on_the_reference_fixture() {
        // 8 cores, SMT2, 32K L1d, 512K L2, 16M L3: the Ryzen-5650G-shaped case.
        let sys = fixture(32 * 1024, 512 * 1024, 16 * 1024 * 1024, 8, 2);
        let s = settings(8);
        let l1 = for_level(&sys, &s, Level::L1).unwrap();
        assert_eq!(l1.bytes_per_thread, 16 * 1024, "L1 = half of 32K");
        assert_eq!(l1.threads, 8, "one thread per physical core");
        assert_eq!(l1.cpus, vec![0, 1, 2, 3, 4, 5, 6, 7]);

        let l2 = for_level(&sys, &s, Level::L2).unwrap();
        assert_eq!(l2.bytes_per_thread, 256 * 1024, "L2 = half of 512K");

        let l3 = for_level(&sys, &s, Level::L3).unwrap();
        // 0.75 × 16M / 8 = 1.5M, and the floor is 2 × 512K = 1M, so 1.5M wins.
        assert_eq!(l3.bytes_per_thread, 1536 * 1024);
        assert!(l3.derivation.contains("L3 domain 0"), "{}", l3.derivation);

        // Only an unpinned request spreads over every logical CPU; an explicit
        // --threads n is obeyed literally at every level.
        let unpinned = Settings {
            threads: None,
            ..s.clone()
        };
        let mem = for_level(&sys, &unpinned, Level::Memory).unwrap();
        assert_eq!(mem.threads, 16, "memory uses every logical CPU");
        // 16 × 16M = 256M < 1 GiB, so the 1 GiB floor governs: 1 GiB / 16.
        assert_eq!(mem.bytes_per_thread, 64 * 1024 * 1024);

        for plan in [l1, l2, l3, mem] {
            assert_eq!(
                plan.bytes_per_thread % ROUND_BYTES,
                0,
                "{:?} not page aligned",
                plan.level
            );
            assert!(plan.bytes_per_thread >= MIN_BANDWIDTH_BYTES);
            assert!(!plan.derivation.is_empty());
        }
    }

    #[test]
    fn memory_cell_grows_with_big_l3() {
        // 256M of L3: 16 × 256M = 4 GiB beats the 1 GiB floor. Asserted against
        // the row's own rule rather than a fixed number of gigabytes, because
        // memory() clamps the target to half of the RAM that is actually free and
        // a CI runner with a couple of GiB free cannot reach 4 GiB. That clamp has
        // been firing as a test failure on every CI run since this line was
        // written: a limit of the machine reported as a fault in the code, which is
        // the same mistake as asserting a measured clock on a shared VM.
        let sys = fixture(48 * 1024, 2 * 1024 * 1024, 256 * 1024 * 1024, 16, 2);
        let mem = for_level(&sys, &settings(16), Level::Memory).unwrap();
        let total = mem.bytes_per_thread * mem.threads;
        let clamped = mem.derivation.contains("clamped");
        assert!(
            total >= 4 * 1024 * 1024 * 1024 || clamped,
            "{total} bytes and the plan does not say why: {}",
            mem.derivation
        );
        // Unclamped, the big L3 has to move the row off its floor.
        assert!(
            total >= MIN_MEMORY_TOTAL_BYTES || clamped,
            "the 256M L3 did not move the row off its floor: {}",
            mem.derivation
        );
        assert!(mem.derivation.contains("total L3"), "{}", mem.derivation);
    }

    #[test]
    fn an_unaffordable_memory_row_says_so_instead_of_lying() {
        // 16 GiB of L3 makes the row want 256 GiB, which no machine that exists
        // can hand to a benchmark. The clamp fires on every host, so it can be
        // asserted on every host — and it has to be, because "clamped" is the
        // phrase `memory_cell_grows_with_big_l3` accepts as an excuse. An escape
        // hatch nobody tests is a test that fails again the next time the wording
        // drifts.
        let sys = fixture(48 * 1024, 2 * 1024 * 1024, 16 * 1024 * 1024 * 1024, 16, 2);
        let mem = for_level(&sys, &settings(16), Level::Memory).unwrap();
        assert!(
            mem.derivation.contains("clamped"),
            "the plan did not admit it could not afford the row: {}",
            mem.derivation
        );
        assert!(
            (mem.bytes_per_thread as u128) * (mem.threads as u128) < 256 * 1024 * 1024 * 1024,
            "the row was not clamped to what the machine can hold"
        );
    }

    #[test]
    fn a_big_l3_does_not_starve_the_latency_chase() {
        // The machine this was found on: a 7800X3D, 96 MB of L3, 16 logical CPUs.
        // max(1 GiB, 16 × L3) ÷ 16 works out at exactly one L3 per thread, which
        // is fine for sixteen bandwidth threads and is *the cache itself* for the
        // latency chase, which runs alone. That cell reported 21.8 ns of "DRAM"
        // latency while the same binary measured 71.6 ns one size step up.
        let l3 = 96 * 1024 * 1024;
        let sys = fixture(32 * 1024, 1024 * 1024, l3, 8, 2);
        let mem = for_level(&sys, &settings(16), Level::Memory).unwrap();

        // The bandwidth row keeps the arithmetic it always had — unless the
        // machine could not afford it, in which case the derivation has to say
        // so. Demanding the exact figure without that escape hatch is the same
        // mistake that has kept CI red on every runner since
        // `memory_cell_grows_with_big_l3` was written: a limit of the host
        // reported as a fault in the code.
        let clamped = mem.derivation.contains("clamped");
        assert!(
            mem.bytes_per_thread == l3 as usize || clamped,
            "bandwidth row changed: {} bytes/thread, {}",
            mem.bytes_per_thread,
            mem.derivation
        );
        // The chase is sized for the one thread that will actually run it — or
        // the plan says out loud that the machine could not afford to.
        assert!(
            mem.latency_bytes_per_thread as u64 >= MIN_MEMORY_L3_MULTIPLE * l3
                || mem
                    .note
                    .as_deref()
                    .is_some_and(|n| n.contains("cache-resident")),
            "chase {} of a {l3} L3 said nothing about it: note {:?}",
            mem.latency_bytes_per_thread,
            mem.note
        );
        assert!(
            mem.derivation.contains("latency chase"),
            "derivation hides the chase size: {}",
            mem.derivation
        );
    }

    #[test]
    fn cache_levels_still_chase_their_own_buffer() {
        // Widening the memory chase must not widen the cache chases: an L1
        // latency figure has to come from inside L1 or it is not one.
        let sys = fixture(32 * 1024, 1024 * 1024, 96 * 1024 * 1024, 8, 2);
        for level in [Level::L1, Level::L2, Level::L3] {
            let p = for_level(&sys, &settings(8), level).unwrap();
            assert_eq!(
                p.latency_bytes_per_thread, p.bytes_per_thread,
                "{level:?} chase was widened"
            );
        }
    }

    #[test]
    fn tiny_l3_domain_forces_fewer_threads_instead_of_an_impossible_buffer() {
        // L2 2M with only 4M of L3 across 8 cores: 0.75×4M/8 = 384K, below the
        // 4M floor (2 × L2), so threads must drop.
        let sys = fixture(64 * 1024, 2 * 1024 * 1024, 4 * 1024 * 1024, 8, 1);
        let l3 = for_level(&sys, &settings(8), Level::L3).unwrap();
        assert!(l3.threads < 8, "threads must shrink: {}", l3.threads);
        assert!(
            l3.bytes_per_thread as u64 >= 2 * (2 * 1024 * 1024) || l3.threads == 1,
            "{}",
            l3.bytes_per_thread
        );
        // The derivation always explains what happened.
        assert!(l3.derivation.contains("floor"), "{}", l3.derivation);
    }

    #[test]
    fn missing_cache_levels_are_typed_errors() {
        let mut sys = fixture(32 * 1024, 512 * 1024, 16 * 1024 * 1024, 4, 1);
        sys.caches.levels.retain(|c| c.level != 2);
        for c in sys.caches.levels.iter_mut() {
            if c.level == 3 {
                c.size_bytes = None;
            }
        }
        sys.caches.l3_domains.clear();
        let e = for_level(&sys, &settings(1), Level::L2).unwrap_err();
        assert!(matches!(e, Error::MissingCache(Level::L2)), "{e:?}");
        // L3 is still listed, it just has no size: that is the VM case, and it
        // is a different truth from "this CPU has no L3".
        let e = for_level(&sys, &settings(1), Level::L3).unwrap_err();
        assert!(
            matches!(e, Error::CacheSizeUnknown(Level::L3)),
            "a present level with no size must not claim the cache is absent: {e}"
        );
        // L1 still works and says so.
        assert!(for_level(&sys, &settings(1), Level::L1).is_ok());
    }

    #[test]
    fn notes_appear_when_the_buffer_outgrows_the_level() {
        let mut sys = fixture(32 * 1024, 512 * 1024, 16 * 1024 * 1024, 4, 1);
        // Shrink L1 to 4K so the half-of-L2 buffer is far bigger than L1.
        for c in sys.caches.levels.iter_mut() {
            if c.level == 1 {
                c.size_bytes = Some(4096);
            }
        }
        let n = oversized_note(&sys, Level::L1, 256 * 1024, 1, 1);
        assert!(n.is_some());
        assert!(n.unwrap().contains("L2-bound"));

        // The L3 aggregate spilling over the L3 must be flagged, and it has to
        // say what it is. "Part of this cell is memory traffic" understated it:
        // a streaming footprint 1.5 x the cache does not miss a third of the
        // time, it misses every time it reuses a line.
        let n = oversized_note(&sys, Level::L3, 8 * 1024 * 1024, 4, 1).unwrap();
        assert!(n.contains("memory-bound"), "{n}");

        // A footprint that only overflows once the copy's second buffer is
        // counted is still an overflow. This is the shape that shipped: 3 MiB x
        // 4 threads fits 16 MiB, the same cells in pairs do not.
        assert!(
            oversized_note(&sys, Level::L3, 3 * 1024 * 1024, 4, 1).is_none(),
            "12 MiB through a 16 MiB L3 is not an overflow"
        );
        let n = oversized_note(&sys, Level::L3, 3 * 1024 * 1024, 4, 2).unwrap();
        assert!(n.contains("memory-bound"), "{n}");
        assert!(n.contains("buffer"), "the note blames the wrong thing: {n}");
    }

    #[test]
    fn clamp_never_goes_below_the_floor() {
        assert_eq!(
            clamp_bytes(0, MIN_BANDWIDTH_BYTES, 4096),
            MIN_BANDWIDTH_BYTES
        );
        assert_eq!(clamp_bytes(9000, MIN_BANDWIDTH_BYTES, 4096), 8192);
        // Rounding down to a 2 MiB page can reach zero; the floor wins, because
        // a cell measured on nothing at all is worse than one on a small buffer.
        assert_eq!(
            clamp_bytes(1_000_000, MIN_BANDWIDTH_BYTES, 2 * 1024 * 1024),
            MIN_BANDWIDTH_BYTES
        );
    }

    #[test]
    fn plan_respects_the_level_filter_and_covers_the_grid() {
        let sys = fixture(32 * 1024, 512 * 1024, 16 * 1024 * 1024, 8, 2);
        let all = plan(&sys, &settings(4)).unwrap();
        assert_eq!(all.len(), 4);
        let only = plan(
            &sys,
            &Settings {
                levels: vec![Level::Memory],
                ..settings(4)
            },
        )
        .unwrap();
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].level, Level::Memory);
    }

    #[test]
    fn an_assumed_l2_says_so_in_the_derivation() {
        // The floor under one thread's share of L3 is two L2s, and on a machine
        // whose firmware is silent about L2 the only number to hand is an eighth
        // of L3. That is a guess which can keep threads the shrink loop would
        // otherwise have dropped, so the plan has to admit it: a reader
        // comparing this machine against one with a reported L2 is comparing a
        // measurement against an assumption and deserves to know.
        let mut sys = fixture(32 * 1024, 512 * 1024, 16 * 1024 * 1024, 8, 2);
        let s = Settings::default();

        let measured = for_level(&sys, &s, Level::L3).unwrap().derivation;
        assert!(
            !measured.contains("assumed"),
            "a reported L2 must not be described as a guess: {measured}"
        );

        if let Some(l2) = sys.caches.levels.iter_mut().find(|c| c.level == 2) {
            l2.size_bytes = None;
        } else {
            panic!("the fixture is supposed to declare an L2");
        }
        let guessed = for_level(&sys, &s, Level::L3).unwrap().derivation;
        assert!(
            guessed.contains("assumed an eighth of L3"),
            "the substitution must be named where the number is shown: {guessed}"
        );
        assert!(
            guessed.contains("floor"),
            "without losing the arithmetic: {guessed}"
        );
    }
}
