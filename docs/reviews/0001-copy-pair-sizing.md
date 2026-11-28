# Review record: cache-level copy cells were sized one buffer at a time

Consulted 2026-11-28, before writing the fix, with an Anthropic model (Claude Code
2.1.322) in zero-tool mode: every tool denied, the brief and the code inlined as text,
nothing on the reviewing machine reachable. Both files are verbatim.

Acted on:

* size the footprint (buffers × bytes) inside the planner rather than halving the
  answer afterwards, so the window, the thread loop and the floor all reason about the
  pair (#10);
* the floor is a footprint floor, not a per-buffer one;
* the thread-shrink loop must be argued against the same floor it later enforces —
  a second bug, visible on parts with little L3 per core;
* "part of this cell is memory traffic" understated a 1.5x overshoot, which misses on
  every reuse; the note now says memory-bound;
* the memory row must not be halved; it claims no residency;
* the latency chase is one chain and gets the whole window, not half of it.

Rejected, with the reason:

* "re-run at 6 threads and see if copy jumps": the pair's aggregate is
  `2 × 0.75 × L3` whatever the thread count, because the per-thread share is
  `0.75 × L3 ÷ threads`. That test could only have returned the same wrong-looking
  number. What was measured instead was the invariance itself — copy at 1, 2 and 5
  threads all gave 12.3 GB/s while the write cell beside it went 19 → 145 → 210 — which
  is a falsifiable version of the same question.
* an old-behaviour flag: it would reproduce a measurement known to be mislabelled.
* the 4K-aliasing point (source and destination both page-aligned, so every load/store
  pair shares bits 11:0): real, but a different effect on the same cell, and it needs
  its own before/after. Still open.

---

## Brief

You are reviewing a bug in the buffer-sizing logic of an open-source Rust cache/memory
benchmark (AIDA64-style grid: Read / Write / Copy in GB/s and Latency in ns for
Memory, L1, L2, L3). Multi-threaded, threads pinned to cores. Project ethic: a cell
must never be readable as something it is not, and every plan carries the arithmetic
that produced it.

## Measured evidence (real hardware, first time this machine has been tested)

Intel Xeon E5-2680 v2 (Ivy Bridge-EP), 10 cores / 20 threads, 1 socket, 1 NUMA node,
L1d 32 KiB/core, L2 256 KiB/core, L3 25 MiB shared, SSE2 kernels, 2.743 GHz measured.
Planned per-thread sizes (from self-test): L1 16K, L2 128K, L3 1.9M, Mem 51.2M.
Threads used by cache cells = 10 (one per physical core).

  L1      Read 736.7   Write 485.8   Copy 398.6   GB/s
  L2      Read 395.1   Write 312.8   Copy 205.9
  L3      Read 213.9   Write 151.2   Copy  13.8   <-- copy is ~11x below its own write
  Mem     Read  39.1   Write  16.0   Copy  11.2   (non-temporal: write 33.8, copy 16.3)

L3 Copy (13.8 GB/s) is indistinguishable from the MEMORY copy figure (11.2 GB/s),
i.e. the "L3" copy cell is measuring DRAM. Spreads are tiny (0.1%), so it is not
noise: it is stably measuring the wrong thing. The same pattern is milder on other
machines this project has measured (an 8-core Zen with 8 MiB L3 reported L3 read 330,
write 308, copy 75 GB/s).

## The code

Module documentation of the sizing module:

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
//!
//! Every plan carries the arithmetic that produced it (`derivation`) plus a
//! note whenever the buffer is bigger than the level it targets, so a cell can
//! never be read as something it is not.

---- CellPlan ----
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
---- l3() ----
fn l3(sys: &SystemInfo, requested: usize) -> Result<Planned> {
    let l3_bytes = data_cache_size(sys, Level::L3)?;
    // The floor under a thread's share is two L2s. On a machine that reports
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

    let mut threads = requested.min(cores_in_domain.len()).max(1);
    // Declared outside the loop and assigned on its first pass: the amount of
    // the domain each thread gets to itself.
    let mut share: usize;
    loop {
        share = ((domain_size as usize) * 3 / 4).max(1) / threads;
        if (share as u64) * 2 >= l2_bytes * 2 || threads == 1 {
            break;
        }
        threads -= 1;
    }

    let lower = (l2_bytes as usize).max(MIN_BANDWIDTH_BYTES) * 2;
    let mut bytes = share.max(lower);
    let mut note_reason = None;
    if bytes > domain_size as usize {
        note_reason = Some(format!(
            "even one thread cannot get a share of L3 that fits; using {} which is larger than \
             the {} domain",
            crate::sysinfo::human_bytes(bytes as u64),
            crate::sysinfo::human_bytes(domain_size)
        ));
        bytes = domain_size as usize;
    }

    let cpus = cores_in_domain[..threads.min(cores_in_domain.len())].to_vec();
    let derivation = format!(
        "0.75 × {} L3 ÷ {threads} core(s) in L3 domain {} = {} per thread (floor 2 × {} L2 = {})",
        crate::sysinfo::human_bytes(domain_size),
        domain.id,
        crate::sysinfo::human_bytes(bytes as u64),
        crate::sysinfo::human_bytes(l2_bytes),
        crate::sysinfo::human_bytes(lower as u64)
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

---- oversized_note() ----
fn oversized_note(
    sys: &SystemInfo,
    level: Level,
    bytes_per_thread: usize,
    threads: usize,
    _cache_bytes: Option<u64>,
) -> Option<String> {
    let per_thread_total = bytes_per_thread;
    let line = sys.caches.line_bytes.unwrap_or(64) as usize;
    let _ = line;
    match level {
        Level::L1 => {
            let l1d = data_cache(sys, 1)?;
            if (per_thread_total as u64) > l1d {
                Some(format!(
                    "buffer exceeds L1d ({} > {}), so this cell is L2-bound",
                    crate::sysinfo::human_bytes(per_thread_total as u64),
                    crate::sysinfo::human_bytes(l1d)
                ))
            } else {
                None
            }
        }
        Level::L2 => {
            let l2 = data_cache(sys, 2)?;
            if (per_thread_total as u64) > l2 {
                Some(format!(
                    "buffer exceeds L2 ({} > {}), so this cell is L3-bound",
                    crate::sysinfo::human_bytes(per_thread_total as u64),
                    crate::sysinfo::human_bytes(l2)
                ))
            } else {
                let l1d = data_cache(sys, 1).unwrap_or(0);
                if (per_thread_total as u64) > l1d {
                    Some(format!(
                        "buffer is {}× L1d, so it is L2-resident as intended",
                        ratio(per_thread_total as u64, l1d)
                    ))
                } else {
                    None
                }
            }
        }
        Level::L3 => {
            let l3 = data_cache(sys, 3)?;
            let aggregate = (per_thread_total as u64) * threads as u64;
            if aggregate > l3 {
                Some(format!(
                    "the {threads} buffers together are {} > {} L3, so part of this cell is \
                     memory traffic",
                    crate::sysinfo::human_bytes(aggregate),
                    crate::sysinfo::human_bytes(l3)
                ))
            } else {
                let l2 = data_cache(sys, 2).unwrap_or(0);
                if l2 > 0 && (per_thread_total as u64) < 2 * l2 {
                    Some(format!(
                        "buffer is under 2 × L2 ({}), so some lines may still be caught by L2",
                        crate::sysinfo::human_bytes(per_thread_total as u64)
                    ))
                } else {
                    None
                }
            }
        }
        Level::Memory => {
            let l3 = data_cache(sys, 3).unwrap_or(0);
            let aggregate = (per_thread_total as u64) * threads as u64;
            let need = MIN_MEMORY_L3_MULTIPLE * l3;
            if l3 > 0 && aggregate < need {
                Some(format!(
                    "working set {} is under {} × total L3 ({}), so cache residency may inflate \
---- runner.rs: where the op meets the plan ----
/// Copy needs two buffers, so the plan's per-thread byte count is what each of
/// them is sized to; the plan already accounts for that.
fn plan_for(work: Work, plan: &CellPlan) -> CellPlan {
    let mut p = plan.clone();
    p.buffers_per_thread = if work.needs_two_buffers() { 2 } else { 1 };
    p.total_bytes = p.bytes_per_thread * p.threads * p.buffers_per_thread;
    p
}
---- bandwidth.rs: which ops need two buffers ----
            Op::CopyNt => Some(Work::CopyNt),
            _ => None,
        }
    }

    pub fn needs_two_buffers(self) -> bool {
        matches!(self, Work::Copy | Work::CopyNt)
    }

    /// Count the destination as well as the source? (PLAN.md rule 12: no by
    /// default, `--copy-counts-both` to change it.)
    pub fn bytes_multiplier(self, copy_counts_both: bool) -> u64 {
        match self {
            Work::Copy | Work::CopyNt if copy_counts_both => 2,
            _ => 1,
        }
    }
}

Non-temporal cells (Write NT, Copy NT) exist only for the Memory level, not for
cache levels. The latency cell is single-threaded and uses one buffer.

## My diagnosis

The per-thread share is computed as 0.75 x L3 / threads (and 0.5 x L1d, 0.5 x L2 for
those levels), and that is the size of ONE buffer. A copy cell allocates two
buffers of that size (source and destination), so its footprint is double the
window the level was sized for: L1 copy pair = 1.0 x L1d, L2 copy pair = 1.0 x L2,
and L3 copy pair = 1.5 x L3. Nothing in the plan, the derivation string or the note
says so, because oversized_note() is handed bytes_per_thread for a single buffer
and is computed before the op is known. The comment on plan_for() asserts "the plan
already accounts for that" - it does not; it only multiplies total_bytes for the
progress reporting.

## My proposed fix

For two-buffer ops, halve the per-thread byte count so the PAIR occupies the same
window a single buffer occupies elsewhere (L3 copy: each buffer 0.375 x L3 / thread),
append to `derivation` the fact that the pair was halved and why, and re-run the
oversize note against the pair so a machine where the floor (2 x L2, or
MIN_BANDWIDTH_BYTES) prevents the pair from fitting says so out loud instead of
printing an L3 number that is really a DRAM number.

## Questions

1. Is halving the right response, or is there a better one (fewer threads for copy
   cells; a different window factor; refusing to run the cell; labelling it without
   resizing)? Rank them and say why.
2. Is halving wrong anywhere I have not thought about - the floor interplay on small
   L3 parts, RSS blowup on the Memory level, the sweep path, cache-line aliasing or
   page-colouring effects from two smaller buffers instead of one bigger one, or the
   false-sharing/pin layout?
3. Ivy Bridge's L3 is victim-cache and inclusive; the E5-2680 v2 also has 20 logical
   CPUs while cache cells use 10. Does that change what "fits in L3" means for a
   copy pair (e.g. should the arithmetic use the whole L3 or a smaller usable
   fraction for inclusive victim L3)?
4. This fix moves published copy numbers (L3 copy will rise a lot, L1/L2 copy some).
   Any correctness reason to keep an "old behaviour" flag, or is a clean break plus a
   re-measured README the honest thing?
5. Anything in the evidence that contradicts my diagnosis, or that I should measure on
   this machine before writing the patch?

Answer in plain prose. Be blunt about what is wrong with the proposal.

---

## Answer

Your diagnosis is right and the evidence confirms it with arithmetic, not just by resemblance. The proposed fix is basically right too, but "halve the per-thread byte count" as written will break in exactly the cases where it matters most. The problem isn't the size of one buffer. The planner is sizing the wrong quantity, and the halving has to happen inside the planner, before the thread-shrink loop and the floor, not after them.

## Checking the diagnosis against the numbers

The L3 share is 0.75 × 25 MiB ÷ 10 = 1.875 MiB, which matches the "1.9M" in the plan. A copy pair is 3.75 MiB per thread, or 37.5 MiB across ten threads: 1.5× L3, as you say.

Your copy kernel uses ordinary stores, so every destination line is fetched before it is written (a read-for-ownership). Copy therefore moves about three bytes of DRAM traffic per counted byte: read the source, fetch the destination, write the destination back. Two checks fall out of that:

- **Memory copy:** 11.2 × 3 = 33.6 GB/s of DRAM traffic.
- **Memory write:** 16.0 × 2 = 32 GB/s, against 33.8 GB/s non-temporal.

So the model holds. Now apply it to the L3 copy cell: 13.8 × 3 = 41 GB/s, which is at or slightly above your measured DRAM read ceiling of 39.1. The "L3" copy cell is DRAM-bound almost entirely, with a sliver of L3 hits.

That points to something your note text gets wrong. The note says "part of this cell is memory traffic". With a cyclic streaming access pattern and near-LRU replacement, a working set 1.5× the cache doesn't give one-third misses. It gives close to 100% misses, because each line is evicted just before it is reused. Ivy Bridge's adaptive replacement keeps a little, which is the sliver you see. Overshoot is a cliff, not a slope, and the note should say "this cell is memory-bound".

The Zen result fits the same story once you include the floor. Assuming 512 KiB of L2 per core:

- The share is 0.75 × 8 MiB ÷ 8 = 768 KiB.
- The floor is 2 × L2 = 1 MiB, so it wins, and the read/write aggregate is already 8 MiB, which is 100% of L3.
- Copy is 16 MiB.
- Zen's L3 is a mostly-exclusive victim cache, so the effective capacity is roughly L3 plus all the L2s, about 12 MiB. Read and write survive at 8 MiB and copy at 16 MiB falls off.

Check that machine's logged L2 size before quoting this.

## A second bug the Zen case exposes

The shrink loop tests `share * 2 >= l2_bytes * 2`, which is just `share >= l2`. The floor applied afterwards is `2 × L2`. So the loop accepts a thread count whose share is then overridden upward by the floor, and the aggregate silently exceeds the 0.75 window. On the Zen it reaches 100% of L3 for plain read/write.

The loop must test against the same `lower` it later enforces. Otherwise the floor and the thread count disagree and nothing reports it.

`oversized_note` makes this worse in three ways:

- It only fires when the aggregate is greater than the full L3, so a 100% fill gets no note.
- It compares against `data_cache(sys, 3)` while the sizing used the smallest domain. On a multi-CCX part those can be different numbers.
- It is handed the size of one buffer.

## 1. Ranking the options

**Best: make the planner size the per-thread footprint, buffers × bytes.** Do this by passing `buffers_per_thread` into `l1`/`l2`/`l3`, so the window, the shrink loop, the floor and the domain clamp all reason about the pair. That is your halving, done in the right place. Plans then have to become per (level, op), not per level, because copy may legitimately end up with a different thread count from read and write in the same row. The grid has to show that when it happens.

**Second: fewer threads for copy, as a fallback only.** This means using it when the floor makes the pair impossible to fit at full thread count, not as the main fix. As the main fix it confounds two variables. L3 bandwidth on the Ivy Bridge ring scales with the number of active cores, so a 6-thread copy cell next to a 10-thread write cell compares a thread count, not an operation.

**Third: label without resizing.** This is honest but it leaves a cell that is a duplicate of the memory row. It is acceptable only as the end state when nothing fits.

**Fourth: refuse the cell.** Print a dash with the reason. Do this only when even one thread can't fit a pair inside the domain. Today the code clamps `bytes = domain_size` for one buffer, which for copy still means a pair twice the domain, labelled L3.

**Worst: a different window factor for copy.** It is halving with the reasoning hidden, and it violates the "every plan carries its arithmetic" rule.

## 2. Where halving goes wrong

**The floor interplay is the real trap.** If you halve after the floor, Zen goes from 768 KiB to 384 KiB per buffer, gets floored straight back to 1 MiB, and nothing changes: the pair is still 2× L3. You have to decide explicitly whether the floor applies to each buffer or to the pair.

I'd apply it to the pair. The floor exists so that L2 can't hold the thread's working set, and L2 sees both streams, so each buffer only needs to be at least L2. Write that into the derivation.

Then think about parts like Sapphire or Emerald Rapids: 2 MiB of L2 per core and about 1.875 MiB of L3 per core. Even read/write can't isolate L3 at full thread count there, and copy will shed more threads than read. The per-op plan and the visible thread count are mandatory on those parts, not cosmetic.

**Don't halve the Memory level.** The memory row wants to be big, and the pair already clears 4× L3 by a wide margin: 51.2M × 10 = 512 MiB per buffer set, against 100 MiB needed. Halving gains nothing there and moves you toward the `MIN_MEMORY_L3_MULTIPLE` boundary on big-L3 chips. The resident set size for the copy pair is 1 GiB on this box, which is fine, but confirm you aren't also holding the read/write buffers at the same time.

**Halving also halves the bytes per trial.** If trial duration or repetition count is derived from bytes, cache-level copy trials get shorter and per-pass overhead grows. Check that the timing logic still meets its minimum duration.

**On the sweep path, the x-axis must be the per-thread footprint, not the per-buffer size.** Otherwise the knees of the copy curve sit 2× to the right of read and write, and the sweep and the grid disagree about where L3 ends.

**Aliasing is pre-existing, not caused by halving, but fix it now.** On Intel, a load whose address matches an in-flight store in bits 11:0 stalls; this is 4K aliasing. If source and destination are both page-aligned, `src[i]` and `dst[i]` alias on every access. That can depress the L1 copy figure (398 vs 486 for write) independently of capacity. Offset the destination by a non-multiple of 4 KiB, for example half a page plus a few cache lines, and record the offset in the plan.

**Page colouring matters mostly at L2.** The L2 is 256 KiB and 8-way, about 32 KiB per way, so physical-page colour affects it. Two smaller buffers are no worse than one larger one, because what counts is the footprint, but random physical pages can cost you a few percent of L2 hits. Huge pages remove the effect if you want to rule it out. The L3 address hashing makes colouring irrelevant at L3.

**False sharing and pinning:** separate per-thread allocations, one node, one thread per core. I see no issue.

**The latency cell is single-buffer and should be untouched.** Make sure the refactor doesn't halve `latency_bytes_per_thread`.

## 3. Inclusive L3 and the 20 logical CPUs

Small correction first: Ivy Bridge-EP's L3 is inclusive, not a victim cache. Intel's server parts moved to a non-inclusive victim L3 only with Skylake-SP.

Inclusive is the case where your current arithmetic is already honest. The L1/L2 contents are duplicated in L3, so the unique capacity is the 25 MiB, with no bonus from the private caches. The 0.75 factor comfortably covers what else occupies an inclusive L3: code, page tables, the OS, and anything DDIO pushes in (it is limited to a couple of ways). No additional factor is needed for the copy pair once the pair is what you size.

Victim caches (Zen, and Skylake-SP and later) go the other way. Their effective capacity is closer to L3 plus all the L2s. That gives you slack, not a tighter limit, so using L3 alone stays the conservative and correct choice.

The 20 logical CPUs don't change capacity. The idle SMT siblings share the cores' L1/L2, not some extra L3. The only risk is other processes being scheduled on those siblings during a run, and that is a noise issue your spreads already rule out.

## 4. Old-behaviour flag

Don't keep one. A flag that reproduces a measurement you now know is mislabelled directly violates the "never readable as something it is not" rule.

Do a clean break instead:

- Re-measure and update the README, with a changelog line saying cache-level copy cells were previously sized per buffer and overflowed the level.
- Bump a result-format or plan version, and keep the derivation in saved results, so old result files can be identified as pre-fix.
- If anyone wants to see the old sizes deliberately, an explicit size override with notes that fire correctly already covers that honestly.

## 5. What to measure before writing the patch

The write-allocate arithmetic above is already strong confirmation, but three cheap experiments would make it airtight and give you numbers for the commit message.

**A copy size sweep at 10 threads.** Use per-buffer sizes from about 256 KiB up to 2 MiB. Expect a sharp cliff around 1.25 MiB per buffer, where the pair aggregate reaches 25 MiB. A cliff, not a ramp, also confirms the "cliff, not slope" point for the note text.

**The current sizes at 6 threads.** The pair aggregate is then 22.5 MiB. If copy jumps from about 14 to well over 100 GB/s, capacity is proven as the cause, as opposed to some kernel problem.

**Performance counters on the current L3 copy cell.** LLC misses (`LONGEST_LAT_CACHE.MISS`, or offcore response), or better, uncore IMC CAS counts per second. You should see roughly 40 GB/s of DRAM traffic from a cell labelled L3. While you're at it, check `LD_BLOCKS_PARTIAL.ADDRESS_ALIAS` on the L1 copy cell to size the 4K-aliasing effect separately.

Expect L1 and L2 copy to rise after the fix as well, since both pairs currently fill their level completely. Don't attribute all of the L1 gain to sizing if you fix the aliasing in the same patch. Measure the two changes separately.
