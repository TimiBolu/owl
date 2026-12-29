#!/usr/bin/env python3
"""Keep the load test's results over time, and draw them.

    history.py add --label "what changed" run1.out run2.out run3.out
    history.py draw

`add` takes the outputs of `storefront load`, keeps the median of each cell in
docs/benchmarks/history.jsonl and draws again. `draw` rewrites the charts and
the tables beside them from that file. Standard library only.
"""

import argparse
import datetime
import html
import json
import platform
import re
import statistics
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

# In the order their colours are given, which is what keeps neighbours apart
# for colour-blind readers. A server keeps its colour whatever else is drawn.
SERVERS = [
    ("Owl bin", "#257de0", "#338ced"),
    ("Owl HTTP", "#f47230", "#e76624"),
    ("PostgreSQL", "#00b894", "#00a888"),
    ("SQLite", "#f2a600", "#d28e05"),
    ("MongoDB", "#ee7fac", "#e24d8b"),
    ("Mongo j:0", "#008a17", "#0aac23"),
]
# The load test's column, the name kept, and what a chart calls it.
COLUMNS = {
    "req/s": "rps",
    "p50 ms": "p50",
    "p99 ms": "p99",
    "MiB": "mib",
    "cpu µs": "cpu",
    "KiB/wr": "kib",
    "flush/wr": "flushes",
    "errors": "errors",
    "slowed": "slowed",
    "add ms": "add",
    "del ms": "remove",
}
CHARTS = [
    ("rps", "Requests a second", "more is better"),
    ("p99", "Slowest 1% of requests, ms", "less is better"),
    ("cpu", "Processor time a request, µs", "less is better"),
]
MIXES = ["reads", "10% write", "writes", "add+remove"]


def read_output(path):
    """The cells of one run, by (mix, clients, server)."""
    cells, header = {}, None
    names = "|".join(re.escape(name) for name, _, _ in SERVERS)
    row = re.compile(rf"^({'|'.join(map(re.escape, MIXES))})\s+(\d+)\s+({names})\s+(.*)$")
    for line in Path(path).read_text().splitlines():
        if line.startswith("mix "):
            # Older runs have fewer columns; the header says which.
            header = re.findall("|".join(re.escape(column) for column in COLUMNS), line)
        found = header and row.match(line)
        if not found:
            continue
        values = [None if value == "-" else float(value) for value in found[4].split()]
        cells[found[1], int(found[2]), found[3]] = {
            COLUMNS[column]: value for column, value in zip(header, values)
        }
    if not cells:
        raise SystemExit(f"{path}: no load test results in it")
    return cells


def medians(runs):
    cells = []
    for mix, clients, server in sorted(set().union(*runs), key=order):
        cell = {"mix": mix, "clients": clients, "server": server}
        found = [run[mix, clients, server] for run in runs if (mix, clients, server) in run]
        for figure in found[0]:
            values = [f[figure] for f in found if f[figure] is not None and f[figure] == f[figure]]
            if values:
                combine = sum if figure == "errors" else statistics.median
                cell[figure] = round(combine(values), 3)
        rates = [f["rps"] for f in found]
        cell["rps_low"], cell["rps_high"] = min(rates), max(rates)
        cells.append(cell)
    return cells


def order(key):
    mix, clients, server = key
    return MIXES.index(mix), clients, [name for name, _, _ in SERVERS].index(server)


def machine():
    try:
        cpu = next(
            line.split(":", 1)[1].strip()
            for line in Path("/proc/cpuinfo").read_text().splitlines()
            if line.startswith("model name")
        )
    except (OSError, StopIteration):
        cpu = platform.processor()
    return f"{cpu}, {platform.system()}"


def commit():
    def git(*arguments):
        return subprocess.run(
            ["git", "-C", str(ROOT), *arguments], capture_output=True, text=True
        ).stdout.strip()

    changed = git("status", "--porcelain", "--untracked-files=no", "--", "src", "apps")
    return git("rev-parse", "--short", "HEAD") + ("+changes" if changed else "")


def style():
    light = "".join(f".s{i}{{fill:{c};stroke:{c}}}" for i, (_, c, _) in enumerate(SERVERS))
    dark = "".join(f".s{i}{{fill:{c};stroke:{c}}}" for i, (_, _, c) in enumerate(SERVERS))
    return (
        "<style>text{font:12px system-ui,sans-serif;fill:#191919}.muted{fill:#666}"
        ".title{font-size:15px;font-weight:600}.head{font-weight:600}.ground{fill:#fff}"
        f".axis{{stroke:#d8d8d8}}.line{{fill:none;stroke-width:2}}{light}"
        "@media(prefers-color-scheme:dark){text{fill:#efefef}.muted{fill:#9c9c9c}"
        f".ground{{fill:#191919}}.axis{{stroke:#3a3a3a}}{dark}}}</style>"
    )


def text(x, y, words, kind="", anchor="start"):
    return f'<text x="{x:.0f}" y="{y:.0f}" class="{kind}" text-anchor="{anchor}">{html.escape(words)}</text>'


def svg(width, height, parts):
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="0 0 {width} {height}">{style()}'
        f'<rect class="ground" width="{width}" height="{height}"/>{"".join(parts)}</svg>\n'
    )


def figure(value):
    if value >= 10000:
        return f"{value / 1000:.1f}k"
    return f"{value:.0f}" if value >= 100 else f"{value:.3g}"


def legend(servers, y):
    parts, x = [], 16
    for i, (name, _, _) in enumerate(SERVERS):
        if name in servers:
            parts.append(f'<rect x="{x}" y="{y - 9}" width="10" height="10" rx="2" class="s{i}"/>')
            parts.append(text(x + 15, y, name))
            x += 34 + len(name) * 7
    return parts


def bars(record, key, title, better):
    """A row of panels for each mix, a panel for each number of clients."""
    cells = [c for c in record["cells"] if key in c]
    if not cells:
        return None
    servers = [name for name, _, _ in SERVERS if any(c["server"] == name for c in cells)]
    counts = sorted({c["clients"] for c in cells})
    panel, step = 300, 16
    height = 30 + len(servers) * step + 14
    width = 16 + panel * len(counts)
    parts = [text(16, 24, f"{title} ({better})", "title")]
    parts.append(text(16, 42, f"{record['date']} · {record['commit']} · {record['label']}", "muted"))
    parts += legend(servers, 64)
    top = 80
    for mix in [m for m in MIXES if any(c["mix"] == m for c in cells)]:
        # One scale along the row, so that more clients can be seen to do more.
        most = max(c[key] for c in cells if c["mix"] == mix)
        for column, clients in enumerate(counts):
            x = 16 + column * panel
            parts.append(text(x, top + 14, f"{mix} · {clients} client{'s' * (clients > 1)}", "head"))
            parts.append(f'<line class="axis" x1="{x}" y1="{top + 22}" x2="{x}" y2="{top + height - 14}"/>')
            for at, server in enumerate(servers):
                found = [c for c in cells if (c["mix"], c["clients"], c["server"]) == (mix, clients, server)]
                if not found:
                    continue
                long = max(1.0, found[0][key] / most * (panel - 90))
                y = top + 24 + at * step
                i = [name for name, _, _ in SERVERS].index(server)
                parts.append(
                    f'<rect class="s{i}" x="{x + 1}" y="{y}" width="{long:.1f}" height="{step - 4}" rx="2">'
                    f"<title>{server}: {found[0][key]:g}</title></rect>"
                )
                parts.append(text(x + long + 6, y + 10, figure(found[0][key]), "muted"))
        top += height
    return svg(width, top + 8, parts)


def over_time(records):
    """Throughput at each recording, a panel for each mix and number of clients.

    The other databases are the control: where they move with Owl, the machine
    moved."""
    latest = records[-1]
    same = [r for r in records if r["machine"] == latest["machine"]]
    keys = sorted({(c["mix"], c["clients"]) for c in latest["cells"]}, key=lambda k: (MIXES.index(k[0]), k[1]))
    counts = sorted({clients for _, clients in keys})
    mixes = [m for m in MIXES if any(mix == m for mix, _ in keys)]
    panel, tall = 300, 190
    width, height = 16 + panel * len(counts), 80 + tall * len(mixes)
    servers = [name for name, _, _ in SERVERS if any(c["server"] == name for r in same for c in r["cells"])]
    parts = [text(16, 24, "Requests a second over time (more is better)", "title")]
    parts.append(text(16, 42, f"{latest['machine']}. Recordings in order, oldest first.", "muted"))
    parts += legend(servers, 64)
    for mix, clients in keys:
        x, y = 16 + counts.index(clients) * panel, 80 + mixes.index(mix) * tall
        series = {
            server: [
                (at, c["rps"])
                for at, r in enumerate(same)
                for c in r["cells"]
                if (c["mix"], c["clients"], c["server"]) == (mix, clients, server)
            ]
            for server in servers
        }
        most = max((v for points in series.values() for _, v in points), default=1)
        wide, deep, base = panel - 70, tall - 60, y + tall - 28
        across = lambda at: x + 40 + (wide / 2 if len(same) == 1 else at * wide / (len(same) - 1))
        parts.append(text(x, y + 14, f"{mix} · {clients} client{'s' * (clients > 1)}", "head"))
        for share in (0, 0.5, 1):
            line = base - share * deep
            parts.append(f'<line class="axis" x1="{x + 36}" y1="{line:.0f}" x2="{x + panel - 24}" y2="{line:.0f}"/>')
            parts.append(text(x + 32, line + 4, figure(most * share), "muted", "end"))
        for server, points in series.items():
            i = [name for name, _, _ in SERVERS].index(server)
            placed = [(across(at), base - v / most * deep, v) for at, v in points]
            if len(placed) > 1:
                path = " ".join(f"{px:.1f},{py:.1f}" for px, py, _ in placed)
                parts.append(f'<polyline class="line s{i}" style="fill:none" points="{path}"/>')
            for px, py, v in placed:
                parts.append(f'<circle class="s{i}" cx="{px:.1f}" cy="{py:.1f}" r="4"><title>{server}: {v:g}</title></circle>')
        for at, record in enumerate(same):
            # Only the ends are named, so that the dates never run together.
            if at in (0, len(same) - 1):
                anchor = "middle" if len(same) == 1 else "start" if at == 0 else "end"
                parts.append(text(across(at), base + 16, f"{record['date']} {record['commit']}", "muted", anchor))
    return svg(width, height, parts)


def tables(record):
    lines = []
    for mix in MIXES:
        cells = [c for c in record["cells"] if c["mix"] == mix]
        if not cells:
            continue
        lines += [
            f"### {mix}",
            "",
            "| Clients | Server | Requests/s (lowest to highest) | p50 ms | p99 ms | CPU µs | KiB a write | Errors | Place p50 ms | Remove p50 ms |",
            "|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|",
        ]
        for c in cells:
            lines.append(
                f"| {c['clients']} | {c['server']} | {c['rps']:,.0f} ({c['rps_low']:,.0f}–{c['rps_high']:,.0f}) "
                f"| {c.get('p50', '–')} | {c.get('p99', '–')} | {c.get('cpu', '–')} | {c.get('kib', '–')} | {c.get('errors', '–')} | {c.get('add', '–')} | {c.get('remove', '–')} |"
            )
        lines.append("")
    return lines


def draw(directory):
    records = [json.loads(line) for line in (directory / "history.jsonl").read_text().splitlines()]
    latest = records[-1]
    lines = [
        "# Benchmarks",
        "",
        "Written by `tools/bench_history/history.py`; do not edit by hand. What the",
        "load test does is in [its README](../../apps/storefront/README.md).",
        "",
        "![Throughput over time](over-time.svg)",
        "",
        f"## Latest: {latest['date']}, `{latest['commit']}`",
        "",
        f"{latest['label']}. {latest['machine']}. Medians of {latest['runs']} runs.",
        "",
    ]
    (directory / "over-time.svg").write_text(over_time(records))
    for key, title, better in CHARTS:
        drawn = bars(latest, key, title, better)
        if drawn:
            (directory / f"latest-{key}.svg").write_text(drawn)
            lines += [f"![{title}](latest-{key}.svg)", ""]
    lines += tables(latest)
    lines += ["## Recordings", "", "| Date | Commit | Runs | What |", "|---|---|---:|---|"]
    lines += [f"| {r['date']} | `{r['commit']}` | {r['runs']} | {r['label']} |" for r in reversed(records)]
    (directory / "README.md").write_text("\n".join(lines) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dir", type=Path, default=ROOT / "docs" / "benchmarks")
    commands = parser.add_subparsers(dest="command", required=True)
    add = commands.add_parser("add")
    add.add_argument("--label", required=True)
    add.add_argument("--commit", default=None)
    add.add_argument("outputs", nargs="+")
    commands.add_parser("draw")
    arguments = parser.parse_args()
    if arguments.command == "add":
        arguments.dir.mkdir(parents=True, exist_ok=True)
        record = {
            "date": datetime.date.today().isoformat(),
            "commit": arguments.commit or commit(),
            "label": arguments.label,
            "machine": machine(),
            "runs": len(arguments.outputs),
            "cells": medians([read_output(path) for path in arguments.outputs]),
        }
        with open(arguments.dir / "history.jsonl", "a") as history:
            history.write(json.dumps(record) + "\n")
    draw(arguments.dir)


if __name__ == "__main__":
    main()
