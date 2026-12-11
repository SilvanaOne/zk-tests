//! Tables from the recorded runs.

use anyhow::Result;
use comfy_table::{Table, presets::UTF8_FULL_CONDENSED};
use merkle_map::record::{STOP_AFTER_DECODE, STOP_AFTER_DERIVE};

use crate::{
    measure::{Run, current_runs},
    point::{Point, RunMode, Workload},
};

/// Which part of the machine a chip belongs to.
fn chip_group(chip: &str) -> usize {
    if ["Sha", "Poseidon", "Keccak"]
        .iter()
        .any(|hash| chip.contains(hash))
    {
        0
    } else if chip.contains("Memory") || chip.contains("PageProt") || chip == "Global" {
        1
    } else if ["Byte", "Range", "Program"].contains(&chip) {
        3
    } else {
        2
    }
}

/// What sets a run apart from the standard one of its arm, workload and batch size.
fn settings(run: &Run, point: &Point) -> String {
    let mut parts = Vec::new();
    if let Some(workers) = run.env.get("SP1_WORKER_NUM_CORE_WORKERS") {
        parts.push(format!("workers={workers}"));
    }
    match point.stop_after {
        STOP_AFTER_DERIVE => parts.push("stop=derive".to_string()),
        STOP_AFTER_DECODE => parts.push("stop=decode".to_string()),
        _ => {}
    }
    if point.sub_batches != 1 {
        parts.push(format!("blocks={}", point.sub_batches));
    }
    if point.key_size != 84 && point.workload != Workload::Append {
        parts.push(format!("key={}", point.key_size));
    }
    if point.value_size != 24 {
        parts.push(format!("value={}", point.value_size));
    }
    if point.read_proofs {
        parts.push("read proofs".to_string());
    }
    if point.external_batch_hash {
        parts.push("external hash".to_string());
    }
    if point.seed != 1 {
        parts.push(format!("seed={}", point.seed));
    }
    if parts.is_empty() {
        "-".to_string()
    } else {
        parts.join(" ")
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / (1u64 << 30) as f64)
}

fn name<T: serde::Serialize>(value: T) -> Result<String> {
    Ok(serde_json::to_value(value)?
        .as_str()
        .unwrap_or("")
        .to_string())
}

/// The hash calls a run made: precompile calls, and BLAKE3's compressions, which have none.
fn hash_calls(run: &Run) -> u64 {
    let counts = run.counts.unwrap_or_default();
    let host = run.host_counts.unwrap_or_default();
    counts.sha_compress + counts.poseidon2 + counts.keccak_permute + host.blake3_compress
}

pub fn print(earlier_builds: bool) -> Result<()> {
    let runs = current_runs(earlier_builds)?;
    let mut table = Table::new();
    table.load_style(UTF8_FULL_CONDENSED);
    table.set_header([
        "arm",
        "workload",
        "k",
        "state",
        "h",
        "settings",
        "mode",
        "status",
        "gas/rec",
        "instr/rec",
        "dw",
        "sha c/rec",
        "p2/rec",
        "kp/rec",
        "b3/rec",
        "wit B/rec",
        "native ms",
        "prove s",
        "shards",
        "M cells",
        "cells/rec",
        "us/gas",
        "RSS GiB",
        "peak GiB",
        "swap+ GiB",
        "other cores",
    ]);
    for run in &runs {
        let Some(point) = &run.point else { continue };
        let k = point.k.max(1) as f64;
        let per = |value: f64| format!("{:.0}", value / k);
        // A run that failed before it finished executing has nothing to show.
        let executed = run.gas.is_some();
        let or_dash = |text: String| if executed { text } else { "-".to_string() };
        let counts = run.counts.unwrap_or_default();
        let sidecar = run.sidecar.clone().unwrap_or_default();
        table.add_row(vec![
            point.arm.name().to_string(),
            serde_json::to_value(point.workload)?
                .as_str()
                .unwrap_or("")
                .to_string(),
            point.k.to_string(),
            point.state.to_string(),
            point.height.to_string(),
            settings(run, point),
            serde_json::to_value(point.mode)?
                .as_str()
                .unwrap_or("")
                .to_string(),
            match run.status.as_str() {
                "stopped" if run.stopped_for_memory() => "stopped: memory".to_string(),
                "stopped" if run.crowded_out() => "stopped: time, busy machine".to_string(),
                "stopped" => "stopped: time".to_string(),
                status => status.to_string(),
            } + if run.earlier_build {
                ", earlier build"
            } else {
                ""
            },
            or_dash(per(run.gas.unwrap_or_default() as f64)),
            or_dash(per(run.cycles as f64)),
            point.arm.digest_bytes().to_string(),
            or_dash(format!("{:.1}", counts.sha_compress as f64 / k)),
            or_dash(format!("{:.1}", counts.poseidon2 as f64 / k)),
            or_dash(format!("{:.1}", counts.keccak_permute as f64 / k)),
            run.host_counts.map_or("-".to_string(), |host| {
                format!("{:.1}", host.blake3_compress as f64 / k)
            }),
            or_dash(per(sidecar.witness_bytes as f64)),
            or_dash(format!("{:.1}", run.native_ms)),
            run.prove_ms
                .map_or("-".to_string(), |ms| format!("{:.1}", ms / 1e3)),
            run.shards
                .map_or("-".to_string(), |shards| shards.to_string()),
            run.trace_area
                .map_or("-".to_string(), |area| format!("{:.1}", area as f64 / 1e6)),
            run.trace_area
                .map_or("-".to_string(), |area| per(area as f64)),
            match (run.prove_ms, run.gas) {
                (Some(ms), Some(gas)) if run.status == "ok" => {
                    format!("{:.1}", ms * 1e3 / gas as f64)
                }
                _ => "-".to_string(),
            },
            run.peak_rss_bytes.map_or("-".to_string(), gib),
            run.peak_footprint_bytes.map_or("-".to_string(), gib),
            run.load
                .map_or("-".to_string(), |load| gib(load.swap_grew_bytes)),
            run.load
                .and_then(|load| load.other_cpu_cores)
                .map_or("-".to_string(), |cores| format!("{cores:.1}")),
        ]);
    }
    println!("{table}");
    println!(
        "dw: digest bytes. kp: Keccak-f[1600] permutations. b3: BLAKE3 compressions, counted on the \
         host, since BLAKE3 has no precompile the executor could count."
    );
    if runs.iter().any(|run| run.earlier_build) {
        println!(
            "An earlier build is a proof of an earlier build of its guest by the same SP1 \
             release, listed because the current build executes the same point with the same \
             witness, instructions, gas, opcodes and precompile calls."
        );
    }
    if runs
        .iter()
        .any(|run| run.status == "stopped" && !run.stopped_for_memory() && run.crowded_out())
    {
        println!(
            "busy machine: other processes used more than half the cores, so the stop says \
             little about the proof, and `run` proves it again."
        );
    }

    let mut chips = Table::new();
    chips.load_style(UTF8_FULL_CONDENSED);
    chips.set_header([
        "arm",
        "workload",
        "k",
        "state",
        "h",
        "settings",
        "mode",
        "M cells",
        "hash %",
        "memory %",
        "instructions %",
        "fixed %",
    ]);
    for run in &runs {
        let Some(point) = &run.point else { continue };
        if run.chip_area.is_empty() {
            continue;
        }
        let mut groups = [0u64; 4];
        for (chip, area) in &run.chip_area {
            groups[chip_group(chip)] += area;
        }
        let total: u64 = groups.iter().sum();
        let mut row = vec![
            point.arm.name().to_string(),
            serde_json::to_value(point.workload)?
                .as_str()
                .unwrap_or("")
                .to_string(),
            point.k.to_string(),
            point.state.to_string(),
            point.height.to_string(),
            settings(run, point),
            name(point.mode)?,
            format!("{:.1}", total as f64 / 1e6),
        ];
        row.extend(
            groups
                .iter()
                .map(|area| format!("{:.1}", *area as f64 / total as f64 * 100.0)),
        );
        chips.add_row(row);
    }
    println!("{chips}");
    if runs.iter().any(|run| {
        run.point
            .as_ref()
            .is_some_and(|point| point.arm.baseline().is_some() && !run.chip_area.is_empty())
    }) {
        println!(
            "BLAKE3 and the no-hash baselines have no hash chip: BLAKE3's work is in the \
             instruction and memory chips. Compare hashes by the cells net of the baseline, below."
        );
    }
    print_net(&runs)?;
    print_outside(&runs)?;
    Ok(())
}

/// Each hash's cost over the no-hash baseline of the same digest width, on the same point.
fn print_net(runs: &[Run]) -> Result<()> {
    let mut table = Table::new();
    table.load_style(UTF8_FULL_CONDENSED);
    table.set_header([
        "arm",
        "workload",
        "k",
        "state",
        "h",
        "settings",
        "mode",
        "dw",
        "calls/rec",
        "Δgas/rec",
        "Δinstr/rec",
        "Δgas/call",
        "ΔM cells",
        "Δcells/rec",
        "Δcells/call",
        "Δshards",
        "Δprove s",
    ]);
    let mut rows = 0;
    for run in runs {
        let Some(point) = &run.point else { continue };
        let Some(baseline) = point.arm.baseline() else {
            continue;
        };
        if baseline == point.arm || run.status != "ok" {
            continue;
        }
        let baseline_id = Point {
            arm: baseline,
            ..point.clone()
        }
        .run_id();
        let Some(base) = runs.iter().find(|base| {
            base.run_id == baseline_id
                && base.status == "ok"
                && (point.mode == RunMode::Execute || base.env == run.env)
        }) else {
            continue;
        };
        let k = point.k.max(1) as f64;
        let calls = hash_calls(run).saturating_sub(hash_calls(base)) as f64;
        // A point that stops before hashing makes a call or two in all, too few to tell a call's
        // cost from everything else that differs from the baseline. So per-call figures need at
        // least one call per record.
        let per_call = |delta: f64| {
            if calls >= k {
                format!("{:.0}", delta / calls)
            } else {
                "-".to_string()
            }
        };
        let gas = run.gas.unwrap_or_default() as f64 - base.gas.unwrap_or_default() as f64;
        let cells = run
            .trace_area
            .zip(base.trace_area)
            .map(|(area, base)| area as f64 - base as f64);
        table.add_row(vec![
            point.arm.name().to_string(),
            name(point.workload)?,
            point.k.to_string(),
            point.state.to_string(),
            point.height.to_string(),
            settings(run, point),
            name(point.mode)?,
            point.arm.digest_bytes().to_string(),
            format!("{:.1}", calls / k),
            format!("{:.0}", gas / k),
            format!("{:.0}", (run.cycles as f64 - base.cycles as f64) / k),
            per_call(gas),
            cells.map_or("-".to_string(), |cells| format!("{:.1}", cells / 1e6)),
            cells.map_or("-".to_string(), |cells| format!("{:.0}", cells / k)),
            cells.map_or("-".to_string(), per_call),
            run.shards
                .zip(base.shards)
                .map_or("-".to_string(), |(shards, base)| {
                    (shards as i64 - base as i64).to_string()
                }),
            run.prove_ms
                .zip(base.prove_ms)
                .map_or("-".to_string(), |(ms, base)| {
                    format!("{:.1}", (ms - base) / 1e3)
                }),
        ]);
        rows += 1;
    }
    if rows > 0 {
        println!("Net of the no-hash baseline of the same digest width, on the same point");
        println!("{table}");
        println!(
            "calls: the arm's own hash calls (SHA-256 compressions, Poseidon2 or Keccak-f \
             permutations, BLAKE3 compressions). Per-call columns need at least one call per \
             record. A baseline proves nothing: it measures what a \
             batch costs besides hashing, plus its own mix of a few instructions per lane for each \
             tree operation. So these figures are each hash less that mix. The mix is the same for \
             every hash of one width and small next to a SHA-256, Keccak-f or BLAKE3 call, but not \
             next to a Poseidon2 call, whose net cost is understated."
        );
    }
    Ok(())
}

/// What the indexed map's batch arms cost on the host: building the state, applying a batch
/// without proofs, writing the witness, and running the guest's engine natively and in the executor.
fn print_outside(runs: &[Run]) -> Result<()> {
    let mut table = Table::new();
    table.load_style(UTF8_FULL_CONDENSED);
    table.set_header([
        "arm",
        "workload",
        "k",
        "state",
        "h",
        "settings",
        "dw",
        "build s",
        "apply ms",
        "apply us/rec",
        "witness ms",
        "native ms",
        "native us/rec",
        "execute ms",
    ]);
    let mut rows = 0;
    for run in runs {
        let Some(point) = &run.point else { continue };
        if point.mode != RunMode::Execute || point.arm.baseline().is_none() || run.gas.is_none() {
            continue;
        }
        let Some(sidecar) = &run.sidecar else {
            continue;
        };
        let k = point.k.max(1) as f64;
        table.add_row(vec![
            point.arm.name().to_string(),
            name(point.workload)?,
            point.k.to_string(),
            point.state.to_string(),
            point.height.to_string(),
            settings(run, point),
            point.arm.digest_bytes().to_string(),
            format!("{:.1}", sidecar.state_build_ms / 1e3),
            format!("{:.1}", sidecar.apply_ms),
            format!("{:.2}", sidecar.apply_ms * 1e3 / k),
            format!("{:.1}", sidecar.witness_ms),
            format!("{:.1}", run.native_ms),
            format!("{:.2}", run.native_ms * 1e3 / k),
            format!("{:.0}", run.execute_ms),
        ]);
        rows += 1;
    }
    if rows > 0 {
        println!("Outside the prover: the indexed map's batch arms on the host, one sample each");
        println!("{table}");
    }
    Ok(())
}
