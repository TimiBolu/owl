#!/usr/bin/env python3
"""Say where commits spent their time, from a file OWL_COMMIT_TRACE wrote.

    report.py trace.log [--gap SECONDS]

The file has a line of running totals after every hundredth flush. Lines
more than --gap seconds apart belong to different bursts of writing (the
cells of a load test, with their rests between); each burst is reported on
its own, from its first line to its last. Standard library only.
"""

import argparse

# Parts of ordering a commit, while readers carry on, and of applying it,
# inside the hold of the state.
IN_ORDER = ["keys", "plan", "validate", "encode", "append", "record"]
IN_HOLD = ["forget", "apply", "unlock"]
IN_APPLY = ["apply_before", "apply_indexes", "apply_references", "apply_row", "apply_budget", "apply_helpers"]


def bursts(path, gap):
    lines = [
        {name: int(value) for name, value in (pair.split("=") for pair in line.split())}
        for line in open(path)
        if line.strip()
    ]
    found = []
    for line in lines:
        if found and line["ms"] - found[-1][-1]["ms"] <= gap * 1000:
            found[-1].append(line)
        else:
            found.append([line])
    return [burst for burst in found if len(burst) > 1]


def report(burst):
    d = {name: burst[-1][name] - burst[0][name] for name in burst[0]}
    seconds, commits = d["ms"] / 1000, d["commits"]
    if not commits or not seconds:
        return
    us = lambda name, over: d[name] / 1000 / max(over, 1)
    print(f"{seconds:.1f} s, {commits / seconds:,.0f} commits/s, {d['flushes'] / seconds:,.0f} flushes/s")
    print(
        f"  a group: {commits / max(d['groups'], 1):.1f} commits; a flush: "
        f"{commits / max(d['flushes'], 1):.1f} commits"
    )
    print(f"  state held for writing {100 * d['hold'] / 1e9 / seconds:.0f}% of the time")
    print("  µs for each commit")
    print(f"    {'whole commit, as its thread saw it':<40}{us('commit', commits):9.1f}")
    print(f"    {'prepared, before it queues':<40}{us('prepare', commits):9.1f}")
    print(f"    {'ordered, with readers going on':<40}{us('order', commits):9.1f}")
    for name in IN_ORDER:
        print(f"      {name:<38}{us(name, commits):9.1f}")
    print(f"    {'state held':<40}{us('hold', commits):9.1f}")
    for name in IN_HOLD:
        print(f"      {name:<38}{us(name, commits):9.1f}")
        if name == "apply":
            for part in IN_APPLY:
                print(f"        {part:<36}{us(part, commits):9.1f}")
            rest = d["apply"] - sum(d[part] for part in IN_APPLY)
            print(f"        {'the rest of apply':<36}{rest / 1000 / commits:9.1f}")
    rest = d["hold"] - sum(d[name] for name in IN_HOLD)
    print(f"      {'the rest of the hold':<38}{rest / 1000 / commits:9.1f}")
    print(f"    {'opening the transaction':<40}{us('begin', commits):9.1f}")
    print(f"    {'closing the transaction':<40}{us('close', commits):9.1f}")
    print(f"    {'after the result':<40}{us('after', commits):9.1f}")
    if d.get("state_reads"):
        print(
            f"    the state taken to read {d['state_reads'] / commits:.1f} times, waiting "
            f"{us('state_read_wait', commits):.1f} µs in all ({us('state_read_wait', d['state_reads']):.2f} each)"
        )
    print("  µs for each group")
    for name, words in [
        ("lock_wait", "leader waits for the commit lock"),
        ("state_wait", "leader waits for the state"),
        ("hold", "state held"),
        ("sync_wait", "leader waits for the flush"),
        ("notify", "handing out results"),
    ]:
        print(f"    {words:<40}{us(name, d['groups']):9.1f}")
    print("  µs for each flush")
    print(f"    {'the flush':<40}{us('flush', d['flushes']):9.1f}")
    print(f"  µs from a result handed over to its follower running: {us('wake', d['followers']):.1f}")
    print()


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("trace")
    parser.add_argument("--gap", type=float, default=3.0)
    arguments = parser.parse_args()
    found = bursts(arguments.trace, arguments.gap)
    if not found:
        raise SystemExit(f"{arguments.trace}: no burst of writing with two lines in it")
    for burst in found:
        report(burst)


if __name__ == "__main__":
    main()
