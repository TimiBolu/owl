#!/usr/bin/env python3
"""Draw the graph benchmark's charts and tables from what it printed.

    report.py

Reads the outputs of `graphbench` kept in docs/benchmarks/graph/ and writes the
charts and README.md beside them. docs/GRAPH_BENCHMARK.md says what they mean.
Standard library only.
"""

import html
import re
from pathlib import Path

HERE = Path(__file__).resolve().parents[2] / "docs" / "benchmarks" / "graph"
SYSTEMS = ["Owl", "PostgreSQL", "SQLite", "MongoDB lists", "MongoDB follows", "Neo4j", "Dgraph"]
NAMES = "|".join(sorted(SYSTEMS, key=len, reverse=True))
KINDS = ["few", "many"]
ONE = ["follow", "unfollow", "change a person"]
HUNDRED = ["follow, 100", "unfollow, 100", "change, 100"]
MIXES = ["reads", "0.2% writes", "31% writes", "writes"]
CLIENTS = [1, 8, 64]
COLUMNS = ["read", "read99", "hops", "write", "write99", "cpu", "flushes", "kib", "again"]


def reads():
    """(kind, read, system, form, relaxed) to (ms, low, high), and each read's question."""
    figures, questions, kind, read = {}, {}, None, None
    row = re.compile(rf"^    ({NAMES})\s+(\S.*?)\s+([\d.]+)  \(([\d.]+) to ([\d.]+)\)$")
    for line in (HERE / "reads.txt").read_text().splitlines():
        if line.startswith("about people of "):
            kind = line.split()[3]
        elif line.startswith("the faster form"):
            break
        elif kind and (title := re.match(r"^(r\d) (.*)$", line)):
            read = title[1]
            questions[read] = title[2]
        elif kind and (found := row.match(line)):
            form = found[2]
            relaxed = form.endswith(" relaxed")
            form = form.removesuffix(" relaxed").strip()
            figures[kind, read, found[1], form, relaxed] = tuple(map(float, found.groups()[2:]))
    return figures, questions


def best(figures, kind, read, system):
    """The fastest form that is not relaxed, as its file and its figures."""
    forms = [(ms, form) for (k, r, s, form, relaxed), ms in figures.items() if (k, r, s, relaxed) == (kind, read, system, False)]
    ms, form = min(forms)
    return form, ms


def writes():
    """(what, clients, system, relaxed) to its figures."""
    cells = {}
    row = re.compile(rf"^(\S.*?)\s+(\d+) ({NAMES})( relaxed)?\s+(\d+)\s+\((\d+) to (\d+)\)\s+(.*)$")
    for name in ("writes.txt", "dgraph-relaxed.txt"):
        for line in (HERE / name).read_text().splitlines():
            if found := row.match(line):
                cell = dict(zip(("rate", "low", "high"), map(int, found.groups()[4:7])))
                rest = [None if value == "-" else float(value) for value in found[8].split()]
                cell |= dict(zip(COLUMNS, rest, strict=True))
                cells[found[1], int(found[2]), found[3], bool(found[4])] = cell
    return cells


def text(x, y, words, kind="", anchor="start"):
    return f'<text x="{x:.0f}" y="{y:.0f}" class="{kind}" text-anchor="{anchor}">{html.escape(words)}</text>'


STYLE = (
    "<style>text{font:12px system-ui,sans-serif;fill:#191919}.muted{fill:#666}"
    ".title{font-size:15px;font-weight:600}.head{font-weight:600}.ground{fill:#fff}"
    ".axis{stroke:#d8d8d8}.owl{fill:#257de0}.other{fill:#a9adb3}"
    "@media(prefers-color-scheme:dark){text{fill:#efefef}.muted{fill:#9c9c9c}"
    ".ground{fill:#191919}.axis{stroke:#3a3a3a}.owl{fill:#338ced}.other{fill:#6d7177}}</style>"
)


def short(value):
    if value >= 10_000:
        return f"{value / 1000:.1f}k"
    if value >= 100:
        return f"{value:,.0f}"
    return f"{value:.{3 if value < 1 else 2 if value < 10 else 1}f}"


def chart(title, note, rows):
    """Rows of panels, each panel (heading, {system: value}) on a scale of its
    own. The bars are named at the left of each row, and only Owl's is coloured."""
    names, panel, step = 122, 252, 16
    tall = 34 + len(SYSTEMS) * step + 12
    width, height = 16 + names + panel * max(map(len, rows)), 58 + tall * len(rows)
    parts = [text(16, 24, title, "title"), text(16, 42, note, "muted")]
    for down, row in enumerate(rows):
        top = 58 + down * tall
        for at, system in enumerate(SYSTEMS):
            parts.append(text(16 + names - 10, top + 36 + at * step, system, "head" if system == "Owl" else "", "end"))
        for across, (heading, values) in enumerate(row):
            x = 16 + names + across * panel
            parts.append(text(x, top + 14, heading, "head"))
            parts.append(f'<line class="axis" x1="{x}" y1="{top + 22}" x2="{x}" y2="{top + 26 + len(SYSTEMS) * step}"/>')
            most = max(values.values())
            for at, system in enumerate(SYSTEMS):
                long = max(1.0, values[system] / most * (panel - 66))
                y = top + 26 + at * step
                kind = "owl" if system == "Owl" else "other"
                parts.append(
                    f'<rect class="{kind}" x="{x + 1}" y="{y}" width="{long:.1f}" height="{step - 4}" rx="2">'
                    f"<title>{system}: {values[system]:g}</title></rect>"
                )
                parts.append(text(x + long + 6, y + 10, short(values[system]), "muted"))
    return (
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">'
        f'{STYLE}<rect class="ground" width="{width}" height="{height}"/>{"".join(parts)}</svg>\n'
    )


def table(headings, rows):
    lines = ["| " + " | ".join(headings) + " |", "|" + "---|" + "---:|" * (len(headings) - 1)]
    return lines + ["| " + " | ".join(row) + " |" for row in rows] + [""]


def main():
    asked, questions = reads()
    done = writes()
    durable = lambda what, clients, key="rate": {s: done[what, clients, s, False][key] for s in SYSTEMS}

    for kind in KINDS:
        panels = [
            (f"{read} {question}", {s: best(asked, kind, read, s)[1][0] for s in SYSTEMS})
            for read, question in questions.items()
        ]
        (HERE / f"reads-{kind}.svg").write_text(
            chart(
                f"Reads about people of {kind} follows, milliseconds (less is better)",
                "One client, the fastest form of each system. Each panel has its own scale. SQLite has no network to cross.",
                [panels[at : at + 3] for at in range(0, 9, 3)],
            )
        )
    (HERE / "writes.svg").write_text(
        chart(
            "Rows written a second by one client (more is better)",
            "On disk before the client is told. Each panel has its own scale. MongoDB's 100 are not atomic together.",
            [[(f"{what}, 1 to a commit", durable(what, 1)) for what in ONE], [(f"{what} to a commit", durable(what, 1)) for what in HUNDRED]],
        )
    )
    (HERE / "mixes.svg").write_text(
        chart(
            "Requests a second, reads and writes mixed (more is better)",
            "Writes are on disk before the client is told, one to a commit. Each panel has its own scale. SQLite has no network to cross.",
            [[(f"{mix} · {n} client{'s' * (n > 1)}", durable(mix, n)) for n in CLIENTS] for mix in MIXES],
        )
    )

    lines = [
        "# Graph benchmark: every figure",
        "",
        "Written by `tools/graph_report/report.py` from the outputs beside it; do not",
        "edit by hand. [The report](../../GRAPH_BENCHMARK.md) says what they mean.",
        "",
    ]
    for kind in KINDS:
        lines += [f"## Reads, people of {kind} follows", "", f"![Reads, {kind} follows](reads-{kind}.svg)", ""]
        lines += ["Milliseconds, the fastest form of each system.", ""]
        lines += table(
            ["", *SYSTEMS],
            [[f"{r} {q}", *(f"{best(asked, kind, r, s)[1][0]:.3f}" for s in SYSTEMS)] for r, q in questions.items()],
        )
    lines += ["## Every form of every read", "", "Milliseconds: the median of the rounds, and the lowest and highest.", ""]
    each = dict.fromkeys((r, s, form, relaxed) for _, r, s, form, relaxed in asked)
    span = lambda ms: f"{ms[0]:.3f} ({ms[1]:.3f}–{ms[2]:.3f})"
    lines += table(
        ["Read", "System", "Form", "Few follows", "Many follows"],
        [[r, s, f"`{form}`" + " relaxed" * relaxed, *(span(asked[k, r, s, form, relaxed]) for k in KINDS)] for r, s, form, relaxed in each],
    )
    lines += ["## Writes and mixes", "", "![Writes by one client](writes.svg)", "", "![Mixes](mixes.svg)", ""]
    lines += ["Rows a second for writes by one client, requests a second for the mixes.", "Processor time is of the whole machine, clients and all.", ""]
    value = lambda number, places: "–" if number is None else f"{number:,.{places}f}"
    for what in ONE + HUNDRED + MIXES:
        rows = []
        for clients in CLIENTS if what in MIXES else [1]:
            for system in SYSTEMS:
                for relaxed in (False, True):
                    if c := done.get((what, clients, system, relaxed)):
                        rows.append(
                            [str(clients), system + " relaxed" * relaxed, f"{c['rate']:,} ({c['low']:,}–{c['high']:,})"]
                            + [value(c[key], 3) for key in COLUMNS[:5]]
                            + [value(c["cpu"], 1), value(c["flushes"], 2), value(c["kib"], 1)]
                        )
        lines += [f"### {what}{' to a commit' if what in HUNDRED else ''}", ""]
        lines += table(
            ["Clients", "System", "A second (lowest–highest)", "Read p50 ms", "p99", "Two hops p50", "Write p50 ms", "p99", "CPU µs", "Flushes a commit", "KiB a commit"],
            rows,
        )
    (HERE / "README.md").write_text("\n".join(lines).rstrip() + "\n")


if __name__ == "__main__":
    main()
