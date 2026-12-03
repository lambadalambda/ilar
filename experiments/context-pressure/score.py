#!/usr/bin/env python3
"""Score one run. Usage: score.py RUN_DIR TRUTH_JSON WINDOW

RUN_DIR holds work/answers.json, events.ndjson (`ilar exec --json`) and
state/ (the session store). Prints one JSON line.
"""

import json
import sys
from pathlib import Path


def usages(node):
    """Every usage object anywhere in a session event."""
    if isinstance(node, dict):
        if "input_tokens" in node and "output_tokens" in node:
            yield node
        for value in node.values():
            yield from usages(value)
    elif isinstance(node, list):
        for value in node:
            yield from usages(value)


def jsonl(path):
    for line in path.read_text(errors="replace").splitlines():
        try:
            yield json.loads(line)
        except json.JSONDecodeError:
            pass


def main():
    run, truth_path, window = Path(sys.argv[1]), Path(sys.argv[2]), int(sys.argv[3])
    truth = json.loads(truth_path.read_text())
    try:
        answers = json.loads((run / "work" / "answers.json").read_text())
    except (OSError, json.JSONDecodeError):
        answers = {}
    if not isinstance(answers, dict):
        answers = {}
    total = sum(len(fields) for fields in truth.values())
    right = sum(
        str((answers.get(name) or {}).get(field)).strip() == str(value)
        for name, fields in truth.items()
        for field, value in fields.items()
        if isinstance(answers.get(name) or {}, dict)
    )

    events = list(jsonl(run / "events.ndjson")) if (run / "events.ndjson").exists() else []
    tools = {}
    for event in events:
        if event.get("type") == "tool_finished":
            tools[event["name"]] = tools.get(event["name"], 0) + 1
    outcome = next((e["outcome"] for e in events if e.get("type") == "turn_done"), "none")

    steps = [u for path in (run / "state").rglob("*.jsonl") for e in jsonl(path) for u in usages(e)]
    prompt = [
        u["input_tokens"] + u.get("cache_read_input_tokens", 0)
        + u.get("cache_creation_input_tokens", 0)
        for u in steps
    ]
    print(json.dumps({
        "run": run.name,
        "score": right,
        "total": total,
        "outcome": outcome,
        "compactions": sum(e.get("type") == "compacted" for e in events),
        "steps": len(steps),
        "max_prompt": max(prompt, default=0),
        "over_window": sum(p > window for p in prompt),
        "input": sum(u["input_tokens"] for u in steps),
        "cached": sum(u.get("cache_read_input_tokens", 0) for u in steps),
        "output": sum(u["output_tokens"] for u in steps),
        "tools": tools,
    }))


if __name__ == "__main__":
    main()
