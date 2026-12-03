"""Summarise allocator trial results as Markdown tables.

    python3 summarise.py memory <directory of rig reports> [--final-window-seconds N]
    python3 summarise.py throughput <pgbench CSV> [--baseline glibc-arena2]

The memory table reads anonymous memory, not total RSS, because file-backed
pages move with host load. The throughput table compares each variant with the
baseline and says whether the difference is larger than the run-to-run spread.
"""

import argparse
import csv
import json
import pathlib
import statistics
import sys

MIB = 1_048_576
SECONDS_PER_DAY = 86_400


def slope_per_second(points):
    """Least-squares slope of (x, y) points, or 0 for fewer than two."""
    if len(points) < 2:
        return 0.0
    mean_x = statistics.fmean(x for x, _ in points)
    mean_y = statistics.fmean(y for _, y in points)
    denominator = sum((x - mean_x) ** 2 for x, _ in points)
    if denominator == 0:
        return 0.0
    return sum((x - mean_x) * (y - mean_y) for x, y in points) / denominator


def memory_row(report, final_window_seconds):
    """One table row for a rig report with a single run.

    The steady state is the mean anonymous memory over the final window, and
    the slope is fitted to that window only, so settling early in the run does
    not read as growth. A run shorter than twice the window after warm-up uses
    the second half of its post-warm-up samples instead.
    """
    run = report["runs"][0] if report.get("runs") else {}
    allocator = run.get("allocator")
    row = {
        "name": report.get("scenario", "?"),
        "status": run.get("status", report.get("status", "?")),
        "image": report.get("image", {}).get("reference", "?"),
        "allocator": (
            f"{allocator['allocator']} (C malloc {allocator.get('c_malloc') or '?'})"
            if allocator
            else "not logged"
        ),
        "client_errors": (run.get("client") or {}).get("errors_total"),
        "r_squared": (run.get("anonymous") or {}).get("r_squared"),
        "steady_anonymous_mib": None,
        "final_window_mib_per_day": None,
        "peak_anonymous_mib": None,
    }
    samples = run.get("samples") or []
    if not samples:
        return row

    points = [(s["elapsed_millis"] / 1000, s["anonymous_bytes"] / MIB) for s in samples]
    warmup = report.get("warmup_seconds", 0)
    after_warmup = [p for p in points if p[0] >= warmup] or points
    end = after_warmup[-1][0]
    span = end - after_warmup[0][0]
    window = final_window_seconds if span >= 2 * final_window_seconds else span / 2
    final = [p for p in after_warmup if p[0] >= end - window]

    row["steady_anonymous_mib"] = round(statistics.fmean(y for _, y in final), 3)
    row["final_window_mib_per_day"] = round(slope_per_second(final) * SECONDS_PER_DAY, 3)
    row["peak_anonymous_mib"] = round(max(y for _, y in points), 3)
    return row


def _figure(value, digits=2):
    return "–" if value is None else f"{value:.{digits}f}"


def memory_table(directory, final_window_seconds):
    """A Markdown table with one row per rig report found under `directory`."""
    reports = sorted(pathlib.Path(directory).rglob("*.json"))
    lines = [
        "| Run | Status | Steady anonymous (MiB) | Final-window slope (MiB/day) | Peak anonymous (MiB) | R² | Client errors | Allocator logged | Image |",
        "|---|---|---|---|---|---|---|---|---|",
    ]
    for path in reports:
        report = json.loads(path.read_text())
        if "runs" not in report:
            continue
        row = memory_row(report, final_window_seconds)
        errors = row["client_errors"]
        errors_text = "–" if errors is None else (f"{errors} ⚠" if errors else "0")
        status = row["status"] if row["status"] == "completed" else f"{row['status']} ⚠"
        lines.append(
            f"| {path.stem} | {status} | {_figure(row['steady_anonymous_mib'])} "
            f"| {_figure(row['final_window_mib_per_day'])} | {_figure(row['peak_anonymous_mib'])} "
            f"| {_figure(row['r_squared'], 3)} | {errors_text} | {row['allocator']} | `{row['image']}` |"
        )
    return "\n".join(lines)


def throughput_groups(rows, baseline):
    """Groups pgbench rows by variant, script and client count.

    Each group has the mean of tps, p50 and p99 over its repeats, the tps
    spread (max minus min), and the difference from the baseline variant with
    the same script and client count. A difference counts as beyond the spread
    only if it is larger than both groups' spreads.
    """
    groups = {}
    for row in rows:
        key = (row["variant"], row["script"], int(row["clients"]))
        groups.setdefault(key, []).append(row)

    summaries = {}
    for (variant, script, clients), members in groups.items():
        tps = [float(m["tps"]) for m in members]
        summaries[(variant, script, clients)] = {
            "variant": variant,
            "script": script,
            "clients": clients,
            "repeats": len(members),
            "tps_mean": round(statistics.fmean(tps), 3),
            "tps_spread": round(max(tps) - min(tps), 3),
            "p50_ms_mean": round(statistics.fmean(float(m["p50_ms"]) for m in members), 3),
            "p99_ms_mean": round(statistics.fmean(float(m["p99_ms"]) for m in members), 3),
        }

    for (variant, script, clients), summary in summaries.items():
        base = summaries.get((baseline, script, clients))
        if base is None or base["tps_mean"] == 0:
            summary["tps_vs_baseline_percent"] = None
            summary["p99_vs_baseline_ms"] = None
            summary["beyond_spread"] = None
            continue
        difference = summary["tps_mean"] - base["tps_mean"]
        summary["tps_vs_baseline_percent"] = round(100 * difference / base["tps_mean"], 3)
        summary["p99_vs_baseline_ms"] = round(summary["p99_ms_mean"] - base["p99_ms_mean"], 3)
        summary["beyond_spread"] = abs(difference) > max(summary["tps_spread"], base["tps_spread"])

    return sorted(summaries.values(), key=lambda s: (s["script"], s["clients"], s["variant"]))


def throughput_table(csv_path, baseline):
    with open(csv_path, newline="") as handle:
        rows = list(csv.DictReader(handle))
    lines = [
        f"Differences are from `{baseline}`. A difference is only a result if it is larger than the spread.",
        "",
        "| Script | Clients | Variant | Repeats | Mean tps | tps spread | p50 (ms) | p99 (ms) | tps vs baseline | p99 vs baseline (ms) | Beyond spread |",
        "|---|---|---|---|---|---|---|---|---|---|---|",
    ]
    for g in throughput_groups(rows, baseline):
        vs = "–" if g["tps_vs_baseline_percent"] is None else f"{g['tps_vs_baseline_percent']:+.2f}%"
        p99 = "–" if g["p99_vs_baseline_ms"] is None else f"{g['p99_vs_baseline_ms']:+.3f}"
        beyond = {True: "yes", False: "no", None: "–"}[g["beyond_spread"]]
        lines.append(
            f"| {g['script']} | {g['clients']} | {g['variant']} | {g['repeats']} | {g['tps_mean']:.1f} "
            f"| {g['tps_spread']:.1f} | {g['p50_ms_mean']:.3f} | {g['p99_ms_mean']:.3f} | {vs} | {p99} | {beyond} |"
        )
    return "\n".join(lines)


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    commands = parser.add_subparsers(dest="command", required=True)
    memory = commands.add_parser("memory")
    memory.add_argument("directory")
    memory.add_argument("--final-window-seconds", type=float, default=3600)
    throughput = commands.add_parser("throughput")
    throughput.add_argument("csv")
    throughput.add_argument("--baseline", default="glibc-arena2")
    args = parser.parse_args(argv)

    if args.command == "memory":
        print(memory_table(args.directory, args.final_window_seconds))
    else:
        print(throughput_table(args.csv, args.baseline))


if __name__ == "__main__":
    main(sys.argv[1:])
