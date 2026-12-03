#!/usr/bin/env python3
"""Generate an incident-audit task: N log dossiers and the fields to find.

Usage: gen_task.py OUT_DIR TRUTH_JSON [--dossiers N] [--kb KB] [--seed S]

OUT_DIR gets TASK.md and dossiers/*.log; TRUTH_JSON stays outside the
directory the agent works in. Same seed, same task.

Every kind of event is logged in several wordings inside one dossier.
A first pilot with one wording per event was solved by grep alone with
19K tokens of context, which measures nothing about context pressure.
"""

import argparse
import json
import random
from pathlib import Path

SERVICES = [
    "auth-gateway", "billing-api", "cart-service", "catalog-search",
    "checkout-web", "inventory-sync", "ledger-writer", "media-resizer",
    "notify-fanout", "order-router", "profile-store", "session-cache",
]
ENGINEERS = [
    "a.okafor", "b.lindqvist", "c.moreau", "d.tanaka", "e.novak",
    "f.haddad", "g.silva", "h.petrov", "i.brennan", "j.mwangi",
]
NOISE = [
    "INFO  {svc} {host} request ok route=/v{n}/items/{id} status=200 dur={ms}ms",
    "INFO  {svc} {host} cache hit key=obj:{id} ttl={n}s",
    "DEBUG {svc} {host} pool stats active={n} idle={m} waiters=0",
    "INFO  {svc} {host} latency p99={ms}ms p50={n}ms window=60s",
    "INFO  {svc} {host} p99 latency {ms} ms over the last minute",
    "WARN  {svc} {host} slow query table=t_{m} dur={ms}ms rows={id}",
    "INFO  {svc} {host} gc pause={n}ms heap={id}MiB",
    "INFO  {svc} {host} healthcheck ok upstreams={m}",
    "DEBUG {svc} {host} trace={trace} span={id} sampled=false",
]
ERRORS = [
    "ERROR {svc} {host} upstream write failed code={code} attempt={n}",
    "FATAL {svc} {host} write path down ({code})",
    '{svc} {host} level=error msg="commit rejected" errcode={code}',
    "[ERR] {host}/{svc}: storage refused the write, error {code}",
]
RESTARTS = [
    "WARN  supervisor restarting service={svc} reason=crashloop",
    "INFO  supervisor {svc} respawned (exit 137)",
    "WARN  init: bringing {svc} back up, attempt {n}",
    "INFO  orchestrator relaunch of {svc} done",
]
ACKS = [
    "INFO  pager page acknowledged engineer={who}",
    "INFO  pager {who} took the page",
    "INFO  pager ack received from {who}",
]
ROLLBACKS = [
    "INFO  deploy rollback completed service={svc} target={v}",
    "INFO  deploy {svc} now serving {v} after revert",
    "INFO  deploy revert of {svc} to {v} finished",
]
PEAKS = [
    "INFO  {svc} {host} latency p99={ms}ms p50={n}ms window=60s",
    "INFO  {svc} {host} p99 latency {ms} ms over the last minute",
]

TASK = """# Incident audit

`dossiers/` holds {n} incident dossiers, one log file each. Audit every
dossier and write `answers.json` in this directory:

```json
{{"INC-0000": {{"root_service": "...", "first_error_code": "...",
  "failing_host": "...", "ack_engineer": "...", "rollback_version": "...",
  "restart_count": 0, "peak_p99_ms": 0}}}}
```

One entry per dossier, keyed by the file name without `.log`. Fields:

- `root_service`: the service that logged the first error-level line of
  the dossier (`ERROR`, `FATAL`, `[ERR]` or `level=error`). It is the
  root cause; later errors in other services are fallout.
- `first_error_code`: the error code (`E` and four digits) on that line.
- `failing_host`: the host on that line.
- `ack_engineer`: who acknowledged the page (not who it was sent or
  escalated to, not who declined, not an acknowledgement that timed out).
- `rollback_version`: the version the root service was rolled back to
  by the rollback that completed (started, aborted or failed rollbacks
  do not count).
- `restart_count`: how many times the root service was restarted
  (integer; skipped restarts and restarts of other services do not
  count).
- `peak_p99_ms`: the highest p99 latency the root service logged
  (integer, milliseconds; other services do not count).

The same kind of event is logged in several different wordings inside
one dossier, so a keyword search misses some of them. Read each dossier
in full. The dossiers are independent, and every field has exactly one
right answer. Finish only when `answers.json` covers all {n} dossiers.
"""


def version(rng):
    return f"v{rng.randint(1, 9)}.{rng.randint(0, 30)}.{rng.randint(0, 99)}"


def dossier(rng, target_bytes):
    root = rng.choice(SERVICES)
    others = [s for s in SERVICES if s != root]
    hosts = {s: [f"{s[:4]}-{rng.randint(10, 99)}" for _ in range(3)] for s in SERVICES}
    code = lambda: f"E{rng.randint(1000, 9999)}"
    truth = {
        "root_service": root,
        "first_error_code": code(),
        "failing_host": rng.choice(hosts[root]),
        "ack_engineer": rng.choice(ENGINEERS),
        "rollback_version": version(rng),
        "restart_count": rng.randint(3, 9),
        "peak_p99_ms": rng.randint(900, 4000),
    }

    def noise(svc):
        # The root stays under its peak; other services may go higher.
        ms = rng.randint(3, 800) if svc == root else rng.randint(3, 6000)
        return rng.choice(NOISE).format(
            svc=svc, host=rng.choice(hosts[svc]), n=rng.randint(1, 60),
            m=rng.randint(1, 40), id=rng.randint(1000, 999999), ms=ms,
            trace=f"{rng.getrandbits(64):016x}",
        )

    count = target_bytes // 93
    lines = [noise(rng.choice(SERVICES)) for _ in range(count)]
    free = set(range(count))

    def place(lo, hi, text):
        # A free slot, so no special line ever overwrites another.
        index = rng.choice([i for i in range(int(count * lo), int(count * hi)) if i in free])
        free.discard(index)
        lines[index] = text

    def error(svc, host, errcode):
        return rng.choice(ERRORS).format(svc=svc, host=host, code=errcode, n=rng.randint(2, 9))

    first = rng.uniform(0.25, 0.4)
    place(first, first + 1 / count, error(root, truth["failing_host"], truth["first_error_code"]))
    after = first + 0.01
    for _ in range(rng.randint(6, 12)):
        svc = rng.choice(others)
        place(after, 0.98, error(svc, rng.choice(hosts[svc]), code()))
    for _ in range(rng.randint(2, 4)):
        place(after, 0.98, error(root, rng.choice(hosts[root]), code()))
    for _ in range(truth["restart_count"]):
        place(after, 0.97, rng.choice(RESTARTS).format(svc=root, n=rng.randint(1, 5)))
    for _ in range(rng.randint(6, 14)):
        place(0.02, 0.97, rng.choice(RESTARTS).format(svc=rng.choice(others), n=rng.randint(1, 5)))
    for _ in range(rng.randint(1, 3)):
        place(after, 0.97, f"INFO  supervisor restart of {root} skipped: backoff active")
    wrong = [e for e in ENGINEERS if e != truth["ack_engineer"]]
    rng.shuffle(wrong)
    place(after, 0.6, f"INFO  pager page sent severity=1 oncall={wrong[0]}")
    place(after, 0.6, f"WARN  pager ack timeout engineer={wrong[0]} after=300s")
    place(after, 0.6, f"INFO  pager page escalated to engineer={wrong[1]}")
    place(after, 0.6, f"INFO  pager {wrong[2]} declined the page")
    place(0.6, 0.8, rng.choice(ACKS).format(who=truth["ack_engineer"]))
    place(0.6, 0.8, f"INFO  deploy rollback started service={root} target={version(rng)}")
    place(0.6, 0.8, f"WARN  deploy rollback aborted service={root} target={version(rng)}")
    place(0.6, 0.8, f"WARN  deploy revert of {root} to {version(rng)} failed its health check")
    place(0.8, 0.97, rng.choice(ROLLBACKS).format(svc=root, v=truth["rollback_version"]))
    place(0.8, 0.97, rng.choice(ROLLBACKS).format(svc=rng.choice(others), v=version(rng)))
    place(after, 0.97, rng.choice(PEAKS).format(
        svc=root, host=rng.choice(hosts[root]), ms=truth["peak_p99_ms"], n=rng.randint(40, 300)))

    out, t, day = [], rng.randint(0, 20 * 3600), rng.randint(10, 28)
    for line in lines:
        t += rng.randint(0, 2)
        out.append(f"2026-11-{day:02d}T{t // 3600 % 24:02d}:"
                   f"{t // 60 % 60:02d}:{t % 60:02d}Z {line}")
    return "\n".join(out) + "\n", truth


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("out_dir", type=Path)
    parser.add_argument("truth", type=Path)
    parser.add_argument("--dossiers", type=int, default=16)
    parser.add_argument("--kb", type=int, default=150)
    parser.add_argument("--seed", type=int, default=1)
    args = parser.parse_args()

    rng = random.Random(args.seed)
    (args.out_dir / "dossiers").mkdir(parents=True, exist_ok=True)
    truth = {}
    for index in range(args.dossiers):
        name = f"INC-{1000 + index * 7 + rng.randint(0, 6)}"
        text, truth[name] = dossier(rng, args.kb * 1024)
        (args.out_dir / "dossiers" / f"{name}.log").write_text(text)
    (args.out_dir / "TASK.md").write_text(TASK.format(n=args.dossiers))
    args.truth.write_text(json.dumps(truth, indent=1))


if __name__ == "__main__":
    main()
