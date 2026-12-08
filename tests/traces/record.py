#!/usr/bin/env python3
# Records the trace of one scenario and writes the labels of its main phase.
#
#   tests/traces/record.py SCENARIO [--wident PATH] [--labels-only]
#
# SCENARIO names tests/traces/SCENARIO.json. That file says which workload
# runs, in which scope, how long the recorder runs before the workload
# starts and after it ends, and what is true of the subject while the
# workload's main phase lasts. The trace goes to SCENARIO.jsonl next to it
# and the labels to SCENARIO.labels.json.
#
# The workload prints the monotonic microseconds at which its main phase
# starts and ends, and may print SUBJECT <unit> when the unit's name is
# only known once it runs, as an application scope's is. Those are the clock the daemon stamps its records with,
# so the labels are placed on the trace's own time axis and nothing is
# timed by hand. Where the main phase lies on that axis is written back
# into the scenario file as "recorded"; with --labels-only the labels are
# written from it again without recording, for when a label is changed.
#
# The trace is about the scenario's subject and what belongs to no subject,
# and is anonymized, so that it is small enough to keep and says nothing
# about anybody else's units.

import argparse
import json
import os
import pathlib
import subprocess
import sys
import time

# The lanes a label may speak about; where it starts and ends are not lanes.
LANES = ("identity", "attention", "cpu", "io", "mem", "scenario", "origin")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("scenario", help="the scenario's name, without any extension")
    parser.add_argument("--wident", help="the wident tool; else build-out/wident of the repository")
    parser.add_argument("--labels-only", action="store_true", help="write the labels again from where the main phase was recorded")
    arguments = parser.parse_args()

    traces = pathlib.Path(__file__).resolve().parent
    root = traces.parent.parent
    spec_path = traces / f"{arguments.scenario}.json"
    spec = json.loads(spec_path.read_text())
    subject = f"user-{os.getuid()}/{spec['subject']}"
    trace = traces / f"{arguments.scenario}.jsonl"
    labels = traces / f"{arguments.scenario}.labels.json"

    if arguments.labels_only:
        recorded = spec.get("recorded")
        if not recorded:
            sys.exit(f"record.py: {spec_path.name} does not say where the main phase was recorded")
    else:
        recorded = record(arguments, spec, traces, trace, root)
        spec["recorded"] = recorded
        spec_path.write_text(json.dumps(spec, indent=1) + "\n")
    if recorded.get("unit"):
        subject = f"user-{os.getuid()}/{recorded['unit']}"

    write_labels(spec, trace, labels, recorded, subject)
    print(
        f"record.py: {trace.name}: the main phase runs {recorded['origin_ms']} to "
        f"{recorded['origin_ms'] + recorded['length_ms']} ms; {len(spec['labels'])} label(s) in {labels.name}"
    )


def record(arguments, spec, traces, trace, root):
    """Runs the recorder and the workload, and says where the main phase lies on the trace's time axis."""
    wident = pathlib.Path(arguments.wident) if arguments.wident else root / "build-out" / "wident"
    if not os.access(wident, os.X_OK):
        sys.exit(f"record.py: {wident} is not there; build it first (just build)")

    recorder = subprocess.Popen(
        [str(wident), "record", "--out", str(trace), "--anonymize", "--subject", f"user-{os.getuid()}/{spec['subject']}"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    try:
        time.sleep(spec["lead_ms"] / 1000)
        workload = subprocess.run([str(traces / spec["workload"])], capture_output=True, text=True)
        if workload.returncode != 0:
            sys.exit(f"record.py: the workload failed:\n{workload.stdout}\n{workload.stderr}")
        time.sleep(spec["tail_ms"] / 1000)
    finally:
        recorder.terminate()
        said, _ = recorder.communicate(timeout=60)
    if recorder.returncode != 0:
        sys.exit(f"record.py: the recorder ended with {recorder.returncode}:\n{said}")

    started = ended = None
    unit = None
    for line in workload.stdout.splitlines():
        words = line.split()
        if words[:1] == ["START"]:
            started = int(words[1])
        if words[:1] == ["END"]:
            ended = int(words[1])
        if words[:1] == ["SUBJECT"]:
            unit = words[1]
    if started is None or ended is None or ended <= started:
        sys.exit(f"record.py: the workload did not say when its main phase ran:\n{workload.stdout}")

    with trace.open() as lines:
        first_line = lines.readline()
    if not first_line:
        sys.exit("record.py: the trace is empty")
    first_us = json.loads(first_line)["t"]
    return {"origin_ms": (started - first_us) // 1000, "length_ms": (ended - started) // 1000, "unit": unit}


def write_labels(spec, trace, labels, recorded, subject):
    """Writes the labels of a recorded trace: every label of the scenario, placed on the trace's time axis."""
    intervals = []
    for label in spec["labels"]:
        margins = ("after_start_ms", "before_end_ms")
        unknown = [name for name in label if name not in LANES and name not in margins]
        if unknown:
            sys.exit(f"record.py: a label says {unknown}, which is no lane")
        interval = {"unit": subject}
        for lane in LANES:
            if lane in label:
                interval[lane] = label[lane]
        interval["from_ms"] = recorded["origin_ms"] + label["after_start_ms"]
        interval["to_ms"] = recorded["origin_ms"] + recorded["length_ms"] - label["before_end_ms"]
        if interval["to_ms"] <= interval["from_ms"]:
            sys.exit(f"record.py: the label from {interval['from_ms']} to {interval['to_ms']} ms is empty")
        intervals.append(interval)
    labels.write_text(json.dumps({"schema": 1, "trace": trace.name, "labels": intervals}, indent=1) + "\n")


if __name__ == "__main__":
    main()
