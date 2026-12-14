#!/usr/bin/env python3
"""Collect paired default-CLI comment lookup evidence for GitHub #645.

Example:
  python3 scripts/bench_comments_645.py \
    --baseline /absolute/v0.7.6/br --baseline-source v0.7.6 \
    --candidate /absolute/candidate/br --candidate-source COMMIT \
    --output /absolute/new-results

The default matrix is 200 and 2,000 issues, each with 50 comments of 1,500
bytes. Both binaries import the same JSONL into separately initialized stores.
Each sample is a fresh process with the default automatic sync behavior; the
filesystem is warm, not a controlled cold cache. AB/BA ordering alternates.
All stdout, stderr, exit codes, binary identities and native per-child CPU/RSS
receipts are retained. SQLite verifies private copies, never the live stores.

Exit zero means all commands and payload/integrity checks passed. It is NOT a
performance threshold or release approval. Measurements include every change
between the supplied binaries, including their build options and schemas.
The script does not qualify #619's writes, WAL recovery, migration, or other
platforms. No fixture cleanup is performed; every run needs a new output path.
"""

import argparse
import datetime
import json
import math
import os
from pathlib import Path
import platform
import shutil
import signal
import sqlite3
import statistics
import subprocess
import sys
import traceback

from bench_bounded_write import (
    Campaign,
    file_record,
    host_state,
    integer_list,
    require,
    row_digest,
    sha256,
    wal_state,
    write_json,
)


SCHEMA = "br.comment-lookup-benchmark.v1"
CREATED = "2026-11-01T00:00:00Z"
COMMENT_KEYS = ("id", "issue_id", "author", "text", "created_at")
SIDES = ("baseline", "candidate")


def issue_id(number):
    return f"probe-{number:05x}"


def expected_comment(number, offset, args):
    identity = number * args.comments_per_issue + offset + 1
    prefix = f"comment-{identity}:"
    return {"id": identity, "issue_id": issue_id(number), "author": "a",
            "text": prefix + "x" * (args.comment_bytes - len(prefix)),
            "created_at": CREATED}


def expected_issue(number):
    issue = {"id": issue_id(number), "title": f"t{number}",
             "status": "closed" if number % 5 else "open", "priority": 2,
             "issue_type": "task", "created_at": CREATED, "updated_at": CREATED}
    if issue["status"] == "closed":
        issue["closed_at"] = "2026-11-02T00:00:00Z"
    return issue


def normalize_comment(comment):
    result = {key: comment[key] for key in COMMENT_KEYS}
    instant = datetime.datetime.fromisoformat(result["created_at"].replace("Z", "+00:00"))
    result["created_at"] = instant.astimezone(datetime.timezone.utc).isoformat()
    return result


def check_comments(comments, number, args):
    require(isinstance(comments, list), "comments must be an array")
    actual = [normalize_comment(comment) for comment in comments]
    expected = [normalize_comment(expected_comment(number, offset, args))
                for offset in range(args.comments_per_issue)]
    require(actual == expected,
            f"wrong comment identity, owner, body, timestamp, count or tie order: {issue_id(number)}")


def check_issue(issue, number, args):
    for key, expected in expected_issue(number).items():
        actual = issue.get(key)
        if key.endswith("_at") and isinstance(actual, str):
            actual = datetime.datetime.fromisoformat(actual.replace("Z", "+00:00"))
            expected = datetime.datetime.fromisoformat(expected.replace("Z", "+00:00"))
        require(actual == expected, f"wrong issue field {key} for {issue_id(number)}")
    check_comments(issue.get("comments", []), number, args)


def environment(workspace):
    # No inherited HOME/user config, engine switches, output modes, preload,
    # credentials, or auto-sync overrides can silently alter this campaign.
    env = {key: os.environ[key] for key in ("PATH", "LANG", "LC_ALL", "TZ")
           if key in os.environ}
    env.update(BEADS_DIR=str(workspace / ".beads"), NO_COLOR="1", RUST_LOG="error",
               XDG_CACHE_HOME=str(workspace / "cache"))
    return env


def run(campaign, binary, workspace, arguments, **context):
    campaign.serial += 1
    prefix = campaign.commands / f"{campaign.serial:06d}"
    command = [str(binary), *arguments]
    usage_path = prefix.with_suffix(".usage.json")
    supervised = [str(campaign.helper), str(usage_path), *command]
    timed_out = False
    before_host = host_state()
    before_wal = wal_state(workspace)
    with prefix.with_suffix(".stdout").open("xb") as stdout, \
            prefix.with_suffix(".stderr").open("xb") as stderr:
        child = subprocess.Popen(supervised, cwd=workspace, env=environment(workspace),
                                 stdin=subprocess.DEVNULL, stdout=stdout, stderr=stderr,
                                 start_new_session=True)
        try:
            child.wait(timeout=campaign.args.timeout_seconds)
        except BaseException as error:
            timed_out = isinstance(error, subprocess.TimeoutExpired)
            if child.poll() is None:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
            if not timed_out:
                raise
    usage, receipt_error = {}, None
    try:
        usage = json.loads(usage_path.read_text())
        require(usage.get("schema") == "br.bounded-write-usage.v1", "unexpected usage schema")
        for key in ("cpu_seconds", "wall_seconds", "peak_rss_bytes", "exit_code"):
            require(isinstance(usage.get(key), (int, float)) and math.isfinite(usage[key])
                    and usage[key] >= 0, f"missing or invalid usage value: {key}")
    except (OSError, ValueError, TypeError, AttributeError) as error:
        receipt_error = str(error)
    row = {**usage, "serial": campaign.serial, "command": command, "workspace": str(workspace),
           "prefix": str(prefix), "timed_out": timed_out, "supervisor_exit_code": child.returncode,
           "usage_receipt_error": receipt_error, "host_before": before_host, "host_after": host_state(),
           "wal_before": before_wal, "wal_after": wal_state(workspace),
           "stdout": file_record(prefix.with_suffix(".stdout")),
           "stderr": file_record(prefix.with_suffix(".stderr")), **context}
    write_json(prefix.with_suffix(".json"), row)
    campaign.rows.append(row)
    require(not timed_out and receipt_error is None and child.returncode == 0
            and usage.get("exit_code") == 0, f"command failed; inspect {prefix}.json and .stderr")
    return row


def output_json(row):
    return json.loads(Path(row["prefix"]).with_suffix(".stdout").read_text())


def make_corpus(path, size, args):
    with path.open("x", encoding="utf-8") as stream:
        for number in range(size):
            issue = expected_issue(number)
            # Deliberately reverse equal-time comments. Returned order must be
            # created_at, id rather than import sequence or table traversal.
            issue["comments"] = [expected_comment(number, offset, args)
                                 for offset in reversed(range(args.comments_per_issue))]
            stream.write(json.dumps(issue, separators=(",", ":")) + "\n")


def check_export(path, size, args):
    seen = set()
    with path.open(encoding="utf-8") as stream:
        for line in stream:
            issue = json.loads(line)
            number = int(issue["id"].removeprefix("probe-"), 16)
            require(0 <= number < size and number not in seen, "unexpected/duplicate exported issue")
            # A clean import can leave the input JSONL untouched. Portable
            # comment arrays have no SQL ordering contract; CLI results do.
            issue["comments"] = sorted(issue.get("comments", []),
                                       key=lambda comment: (comment["created_at"], comment["id"]))
            check_issue(issue, number, args)
            seen.add(number)
    require(len(seen) == size, "export lost issues")


def snapshot(workspace, destination, size, args):
    """Retain an independent SQLite read of a quiescent private DB-family copy."""
    destination.mkdir()
    database = workspace / ".beads" / "beads.db"
    for suffix in ("", "-wal", "-shm", "-journal"):
        source = Path(str(database) + suffix)
        if source.exists():
            shutil.copyfile(source, destination / ("beads.db" + suffix))
    connection = sqlite3.connect((destination / "beads.db").as_uri() + "?mode=ro", uri=True)
    connection.row_factory = sqlite3.Row
    try:
        connection.execute("PRAGMA query_only=ON")
        integrity = [row[0] for row in connection.execute("PRAGMA integrity_check")]
        require(integrity == ["ok"], f"independent integrity check failed: {integrity}")
        require(not list(connection.execute("PRAGMA foreign_key_check")), "foreign-key violation")
        require(connection.execute("SELECT count(*) FROM issues").fetchone()[0] == size,
                "wrong stored issue count")
        require(connection.execute("SELECT count(*) FROM comments").fetchone()[0]
                == size * args.comments_per_issue, "wrong stored comment count")
        # Read each stored comment once and compare to the generator, not to
        # the candidate's own output. This also checks unrelated payloads.
        for number in range(size):
            comments = [dict(row) for row in connection.execute(
                "SELECT id, issue_id, author, text, created_at FROM comments "
                "WHERE issue_id=? ORDER BY created_at, id", (issue_id(number),))]
            row = connection.execute("SELECT * FROM issues WHERE id=?", (issue_id(number),)).fetchone()
            require(row is not None, f"missing stored issue: {issue_id(number)}")
            issue = dict(row)
            issue["comments"] = comments
            check_issue(issue, number, args)
        tables = {table: row_digest(connection.execute(f"SELECT * FROM {table} ORDER BY rowid"))
                  for table in ("issues", "comments", "labels", "dependencies", "events", "config")}
        result = {"sqlite_version": sqlite3.sqlite_version, "integrity": integrity,
                  "user_version": connection.execute("PRAGMA user_version").fetchone()[0],
                  "tables": tables, "foreign_key_check": []}
    finally:
        connection.close()
    write_json(destination / "verification.json", result)
    return result


def prepare(campaign, side, size, corpus):
    root = campaign.output / f"n{size}" / side
    workspace = root / "workspace"
    workspace.mkdir(parents=True)
    binary = getattr(campaign.args, side)
    context = {"kind": "control", "side": side, "issues": size}
    run(campaign, binary, workspace, ["init", "--prefix", "probe"], phase="init", **context)
    jsonl = workspace / ".beads" / "issues.jsonl"
    shutil.copyfile(jsonl, root / "init-issues.jsonl")
    shutil.copyfile(corpus, jsonl)
    run(campaign, binary, workspace, ["sync", "--import-only", "--force", "--json"],
        phase="import", **context)
    run(campaign, binary, workspace, ["sync", "--flush-only", "--json"], phase="export", **context)
    check_export(jsonl, size, campaign.args)
    before = snapshot(workspace, root / "before", size, campaign.args)
    write_json(root / "fixture.json", {"corpus": file_record(corpus),
               "database": file_record(workspace / ".beads" / "beads.db"),
               "wal": wal_state(workspace), "issues": size,
               "comments": size * campaign.args.comments_per_issue,
               "comment_bytes": campaign.args.comment_bytes})
    return {"root": root, "workspace": workspace, "before": before, "jsonl": jsonl}


def summaries(rows):
    results = []
    dimensions = sorted({(row["issues"], row["workload"]) for row in rows if row["kind"] == "sample"})
    for size, workload in dimensions:
        result = {"issues": size, "workload": workload, "sides": {}, "candidate_over_baseline": {}}
        for side in SIDES:
            samples = [row for row in rows if row["kind"] == "sample" and not row["warmup"]
                       and row["issues"] == size and row["workload"] == workload and row["side"] == side]
            result["sides"][side] = {"samples": len(samples)}
            for metric in ("wall_seconds", "cpu_seconds", "peak_rss_bytes"):
                values = [row[metric] for row in samples]
                result["sides"][side][metric] = {"median": statistics.median(values),
                                                  "min": min(values), "max": max(values)}
        for metric in ("wall_seconds", "cpu_seconds", "peak_rss_bytes"):
            baseline = result["sides"]["baseline"][metric]["median"]
            candidate = result["sides"]["candidate"][metric]["median"]
            result["candidate_over_baseline"][metric] = candidate / baseline if baseline else None
        results.append(result)
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    for side in SIDES:
        parser.add_argument(f"--{side}", type=Path, required=True)
        parser.add_argument(f"--{side}-source", required=True)
        parser.add_argument(f"--{side}-build", default="unspecified; no matched-build claim")
        parser.add_argument(f"--{side}-lockfile", type=Path)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--sizes", type=integer_list, default=[200, 2000])
    parser.add_argument("--comments-per-issue", type=int, default=50)
    parser.add_argument("--comment-bytes", type=int, default=1500)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--warmups", type=int, default=1)
    parser.add_argument("--timeout-seconds", type=float, default=600)
    parser.add_argument("--reserve-mib", type=int, default=512)
    parser.add_argument("--cc", default="cc")
    parser.add_argument("--comparison-kind", choices=("release", "calibration"), default="release")
    args = parser.parse_args()
    require(sys.platform in ("linux", "darwin"), "native usage measurement requires Linux or macOS")
    require(args.sizes and all(size >= 20 for size in args.sizes), "every size must contain at least 20 issues")
    require(args.comments_per_issue >= 2 and args.comment_bytes >= 32, "need at least two comments of 32+ bytes")
    require(args.repeats >= 1 and args.warmups >= 0 and math.isfinite(args.timeout_seconds)
            and args.timeout_seconds > 0
            and args.reserve_mib >= 0, "invalid sampling or resource limits")
    for side in SIDES:
        binary = getattr(args, side)
        require(binary.is_absolute() and binary.is_file() and os.access(binary, os.X_OK),
                f"{side} must be an absolute executable path")
        setattr(args, side, binary.resolve())
    same_binary = sha256(args.baseline) == sha256(args.candidate)
    require(not same_binary or args.comparison_kind == "calibration",
            "identical binaries require --comparison-kind calibration")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    campaign = Campaign(args, output)
    metadata = {"schema": SCHEMA, "started_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
                "arguments": {key: str(value) if isinstance(value, Path) else value
                              for key, value in vars(args).items()},
                "comparison_kind": args.comparison_kind, "identical_binaries": same_binary,
                "platform": platform.platform(), "machine": platform.machine(), "python": sys.version,
                "cpu_count": os.cpu_count(),
                "host_boot_id": Path("/proc/sys/kernel/random/boot_id").read_text().strip()
                if Path("/proc/sys/kernel/random/boot_id").exists() else None,
                "cache": "fresh processes, warm filesystem; no controlled cold-cache claim",
                "sync": "default automatic import/flush; no diagnostic no-auto flags",
                "environment": "PATH/LANG/LC_ALL/TZ only; fixed BEADS_DIR/NO_COLOR/RUST_LOG/XDG_CACHE_HOME; no HOME",
                "source_binding": "operator-supplied source/build descriptions; binary and lockfile hashes recorded",
                "scope": "comment lookup measurements and payload preservation; not release approval",
                "binaries": {}, "harness_sources": {}}
    try:
        campaign.reserve(sum(args.sizes) * args.comments_per_issue * (args.comment_bytes + 400) * 16)
        for source in (Path(__file__), Path(__file__).with_name("bench_bounded_write.py")):
            shutil.copyfile(source, output / source.name)
            metadata["harness_sources"][source.name] = file_record(output / source.name)
        metadata["usage_supervisor"] = campaign.build_helper()
        for side in SIDES:
            binary = getattr(args, side)
            row = run(campaign, binary, output, ["--version"], kind="control", phase="version", side=side)
            lockfile = getattr(args, f"{side}_lockfile")
            metadata["binaries"][side] = {"path": str(binary), **file_record(binary),
                "version": Path(row["prefix"]).with_suffix(".stdout").read_text().strip(),
                "source": getattr(args, f"{side}_source"), "build": getattr(args, f"{side}_build"),
                "lockfile": {"path": str(lockfile.resolve()), **file_record(lockfile)} if lockfile else None}
        write_json(output / "metadata.json", metadata)
        for size_index, size in enumerate(args.sizes):
            corpus = output / f"n{size}.jsonl"
            make_corpus(corpus, size, args)
            pair = {side: prepare(campaign, side, size, corpus) for side in SIDES}
            targets = [index * (size - 1) // 19 for index in range(20)]
            workloads = [("show1", [size // 2]), ("comments-list", [size // 2]), ("show20", targets)]
            for repeat in range(args.warmups + args.repeats):
                for workload_index, (workload, numbers) in enumerate(workloads):
                    order = list(SIDES)
                    if (size_index + repeat + workload_index) % 2:
                        order.reverse()
                    for side in order:
                        arguments = ["comments", "list", issue_id(numbers[0]), "--json"] \
                            if workload == "comments-list" else ["show", *map(issue_id, numbers), "--json"]
                        row = run(campaign, getattr(args, side), pair[side]["workspace"], arguments,
                                  kind="sample", issues=size, side=side, workload=workload, repeat=repeat,
                                  warmup=repeat < args.warmups, pair_order=order)
                        returned = output_json(row)
                        if workload == "comments-list":
                            check_comments(returned, numbers[0], args)
                        else:
                            require(isinstance(returned, list) and len(returned) == len(numbers),
                                    "show returned wrong issue count or output shape")
                            for issue, number in zip(returned, numbers):
                                check_issue(issue, number, args)
            for side in SIDES:
                fixture = pair[side]
                after = snapshot(fixture["workspace"], fixture["root"] / "after", size, args)
                require(after == fixture["before"], f"{side} reads changed stored data")
                check_export(fixture["jsonl"], size, args)
                require(file_record(getattr(args, side))["sha256"] == metadata["binaries"][side]["sha256"],
                        f"{side} binary changed during the campaign")
        result = {"schema": SCHEMA, "commands_and_correctness_passed": True,
                  "release_qualified": False, "comparison_kind": args.comparison_kind,
                  "measurements": summaries(campaign.rows),
                  "limits": ["Descriptive same-host measurements, not a calibrated performance gate.",
                             "No migration, recovery, comment-write or cross-platform qualification.",
                             "Different build descriptions prevent attributing changes solely to the engine."]}
        write_json(output / "summary.json", result)
        print(json.dumps(result, indent=2))
    except BaseException as error:
        write_json(output / "failure.json", {"schema": SCHEMA, "error": str(error),
                   "traceback": traceback.format_exc(), "completed_commands": len(campaign.rows),
                   "release_qualified": False})
        raise


if __name__ == "__main__":
    main()
