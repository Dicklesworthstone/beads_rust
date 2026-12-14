#!/usr/bin/env python3
"""Reproduce #645 on official v0.7.6 binaries; no candidate/import qualification.

This packages the recorded seeding/diagnostic steps. It reuses the checked-in
benchmark's generator, private-copy oracle, environment and usage supervisor.
Inputs are never modified. Outputs are retained in a new directory.
"""

import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import sqlite3
import struct
import subprocess
import sys
import time

sys.path.insert(0, str(Path(__file__).resolve().parents[4] / "scripts"))
import bench_comments_645 as bench


BINARIES = {
    "gnu": "73cbef7f11680b8349ef5b465d002e404272cc6c06b0f95a86035b488b1844b9",
    "musl": "88fc6a78b01ddd5c256de086643df219b3aef6448574ae9199c492a1ec17f3f6",
}
CORPUS_SHA256 = "0c62334e3c02add22387fb277a9c3895447a4e43e41068f6f7b0f3a734965887"


def content_hash(number):
    # v0.7.6 src/util/hash.rs: 15 populated/optional slots and 17 reserved
    # slots, including the reserved timeout string "0". Comments are excluded.
    fields = [f"t{number}", "", "", "", "", "closed" if number % 5 else "open",
              "2", "task", "", "", "", "", "", "", ""]
    fields += [""] * 4 + ["0"] + [""] * 12
    digest = hashlib.sha256()
    for value in fields:
        encoded = value.encode()
        digest.update(struct.pack("<Q", len(encoded)))
        digest.update(encoded)
    return digest.hexdigest()


def seed(args, output):
    source = args.seed_workspace.resolve() / ".beads"
    bench.require(not output.is_relative_to(source), "output must be outside the seed store")
    bench.require(bench.wal_state(args.seed_workspace)["bytes"] <= 32,
                  "seed must be quiescent with no WAL frames")
    workspace = output / "workspace"
    workspace.mkdir()
    beads = workspace / ".beads"
    shutil.copytree(source, beads)
    shutil.copyfile(beads / "issues.jsonl", output / "original-200-issues.jsonl")
    corpus = output / "n2000.jsonl"
    bench.make_corpus(corpus, 2000, args)
    bench.require(bench.sha256(corpus) == CORPUS_SHA256, "unexpected generated corpus")
    shutil.copyfile(corpus, beads / "issues.jsonl")
    modified_seconds = int(time.time())
    os.utime(beads / "issues.jsonl", (modified_seconds, modified_seconds))
    connection = sqlite3.connect(beads / "beads.db")
    try:
        connection.execute("PRAGMA foreign_keys=ON")
        connection.execute("PRAGMA cache_size=-4096")
        bench.require(connection.execute("PRAGMA user_version").fetchone()[0] == 19,
                      "expected genuine v0.7.6 schema 19")
        bench.require(connection.execute("SELECT count(*) FROM issues").fetchone()[0] == 200,
                      "source must contain 200 issues")
        bench.require(connection.execute("SELECT count(*) FROM comments").fetchone()[0] == 10000,
                      "source must contain 10000 comments")
        schema = list(connection.execute(
            "SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name"))
        for issue_id, stored in connection.execute("SELECT id,content_hash FROM issues"):
            number = int(issue_id.removeprefix("probe-"), 16)
            bench.require(issue_id == bench.issue_id(number) and 0 <= number < 200
                          and content_hash(number) == stored, "wrong seed issue or content hash")
        row_hashes = {}
        digest = hashlib.sha256()
        with (beads / "issues.jsonl").open("rb") as stream:
            for raw in stream:
                line = raw.strip()
                issue = json.loads(line)
                number = int(issue["id"][6:], 16)
                row_hashes[issue["id"]] = hashlib.sha256(line).hexdigest()
                digest.update(line + b"\n")
                if number < 200:
                    continue
                issue_hash = content_hash(number)
                connection.execute(
                    "INSERT INTO issues (id,content_hash,title,status,priority,issue_type,"
                    "created_at,updated_at,closed_at) VALUES (?,?,?,?,?,?,?,?,?)",
                    (issue["id"], issue_hash, issue["title"], issue["status"], issue["priority"],
                     issue["issue_type"], issue["created_at"].replace("Z", "+00:00"),
                     issue["updated_at"].replace("Z", "+00:00"),
                     issue.get("closed_at", "").replace("Z", "+00:00") or None))
                connection.execute("INSERT INTO export_hashes (issue_id,content_hash) VALUES (?,?)",
                                   (issue["id"], issue_hash))
                connection.executemany(
                    "INSERT INTO comments (id,issue_id,author,text,created_at) VALUES (?,?,?,?,?)",
                    ((c["id"], c["issue_id"], c["author"], c["text"],
                      c["created_at"].replace("Z", "+00:00")) for c in issue["comments"]))
        stat = (beads / "issues.jsonl").stat()
        modified = datetime.datetime.fromtimestamp(
            modified_seconds, datetime.timezone.utc).isoformat()
        source_hash = digest.hexdigest()
        fast = (f"v1;{source_hash};{stat.st_size};{modified};"
                f"{stat.st_ctime_ns // 1000000000}.{stat.st_ctime_ns % 1000000000};"
                f"{stat.st_dev};{stat.st_ino}")
        metadata = {"jsonl_content_hash": source_hash, "jsonl_mtime": modified,
                    "jsonl_size": str(stat.st_size), "jsonl_fast_witness": fast,
                    "jsonl_row_hashes": json.dumps(row_hashes, separators=(",", ":"), sort_keys=True),
                    "jsonl_row_receipt_version": "1", "jsonl_unimported_source": "false",
                    "needs_flush": "false"}
        # metadata.key has a nonunique index in genuine schema 19. Do not
        # introduce a different schema merely to use an UPSERT clause.
        for key, value in metadata.items():
            changed = connection.execute("UPDATE metadata SET value=? WHERE key=?", (value, key)).rowcount
            bench.require(changed == 1, f"unexpected metadata multiplicity: {key}")
        connection.commit()
        checkpoint = list(connection.execute("PRAGMA wal_checkpoint(TRUNCATE)"))
        bench.require(list(connection.execute(
            "SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name")) == schema,
            "seeding changed schema DDL")
    finally:
        connection.close()
    bench.check_export(beads / "issues.jsonl", 2000, args)
    verified = bench.snapshot(workspace, output / "before", 2000, args)
    bench.write_json(output / "seed.json", {
        "kind": "stock-SQLite-seeded synthetic read-path-only fixture",
        "sqlite_version": sqlite3.sqlite_version, "schema_source": str(source),
        "schema_ddl_preserved": True, "schema_version": verified["user_version"],
        "issues": 2000, "comments": 100000, "comment_bytes": 1500,
        "database": bench.file_record(beads / "beads.db"), "corpus": bench.file_record(corpus),
        "metadata_keys_updated": list(metadata), "checkpoint": checkpoint,
        "cli_import_qualified": False, "release_qualified": False})
    return workspace, verified


def diagnostic(output, workspace, helper, binary, target, level):
    folder = output / f"{target}-{level}"
    folder.mkdir()
    env = bench.environment(workspace)
    env["RUST_LOG"] = level
    command = [str(binary), "-v" if level == "info" else "-vv", "show", "probe-003e8", "--json"]
    with (folder / "stdout.json").open("xb") as stdout, (folder / "stderr.log").open("xb") as stderr:
        child = subprocess.Popen([str(helper), str(folder / "usage.json"), *command],
                                 cwd=workspace, env=env, stdout=stdout, stderr=stderr,
                                 stdin=subprocess.DEVNULL, start_new_session=True)
        try:
            child.wait(timeout=600)
        except BaseException:
            if child.poll() is None:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
            raise
    bench.write_json(folder / "command.json", {"command": command, "environment": env,
                     "exit_code": child.returncode, "binary": bench.file_record(binary)})
    bench.require(child.returncode == 0, f"diagnostic failed: {folder}")
    usage = json.loads((folder / "usage.json").read_text())
    bench.require(usage["exit_code"] == 0, "usage receipt reports failure")
    returned = json.loads((folder / "stdout.json").read_text())
    bench.require(isinstance(returned, list) and len(returned) == 1, "wrong show output")
    bench.check_issue(returned[0], 1000, argparse.Namespace(comments_per_issue=50, comment_bytes=1500))
    return folder


def opcode_proof(log, roots):
    # Match the actual completed program, not its preceding planner intent.
    active = None
    matches = []
    with log.open() as stream:
        for line in stream:
            begin = re.search(r"vdbe statement begin program_id=(\d+) ", line)
            if begin:
                active = {"program_id": int(begin[1]), "begin": line.strip(), "opened_cursors": []}
            if active is not None and "vdbe-open-storage-cursor:" in line:
                active["opened_cursors"].extend({"cursor_id": int(cursor), "root_page": int(root)}
                    for cursor, root in re.findall(r"vdbe-open-storage-cursor:(\d+):(\d+):", line))
            if active is not None and "vdbe statement done" in line:
                if "opcode_count=500859" in line and "result_rows=50" in line:
                    active["done"] = line.strip()
                    matches.append(active)
                active = None
    bench.require(len(matches) == 1, "expected exactly one 500859-opcode/50-row comment program")
    proof = matches[0]
    bench.require(proof["opened_cursors"] == [{"cursor_id": 0, "root_page": roots["comments"]}],
                  "comment program did not execute the expected table-only scan")
    return {**proof, "log": bench.file_record(log), "opcode_count": 500859,
            "result_rows": 50, "index_cursor_opened": False}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seed-workspace", type=Path, required=True)
    parser.add_argument("--gnu", type=Path, required=True)
    parser.add_argument("--musl", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--cc", default="cc")
    args = parser.parse_args()
    args.comments_per_issue, args.comment_bytes = 50, 1500
    for target, expected in BINARIES.items():
        binary = getattr(args, target).resolve()
        bench.require(binary.is_file() and os.access(binary, os.X_OK)
                      and bench.sha256(binary) == expected, f"wrong official v0.7.6 {target} executable")
        setattr(args, target, binary)
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    try:
        workspace, before = seed(args, output)
        meter = bench.Campaign(args, output)
        helper_receipt = meter.build_helper()
        database = workspace / ".beads/beads.db"
        original_db = bench.file_record(database)
        original_jsonl = bench.file_record(workspace / ".beads/issues.jsonl")
        bench.require(bench.wal_state(workspace)["bytes"] <= 32, "seed WAL contains frames")
        con = sqlite3.connect((output / "before/beads.db").as_uri() + "?mode=ro", uri=True)
        try:
            roots = dict(con.execute(
                "SELECT name,rootpage FROM sqlite_master WHERE name IN ('comments','idx_comments_issue')"))
        finally:
            con.close()
        proofs = {}
        for target in BINARIES:
            for level in ("info", "debug"):
                folder = diagnostic(output, workspace, meter.helper, getattr(args, target), target, level)
                if level == "debug":
                    proofs[target] = opcode_proof(folder / "stderr.log", roots)
        journal = bench.file_record(Path(str(database) + "-journal"))
        byte_unchanged = (bench.file_record(database) == original_db
                          and bench.wal_state(workspace)["bytes"] <= 32
                          and (journal is None or journal["bytes"] == 0))
        if not byte_unchanged:
            bench.require(bench.snapshot(workspace, output / "after", 2000, args) == before,
                          "reads changed stored data")
        bench.require(bench.file_record(workspace / ".beads/issues.jsonl") == original_jsonl,
                      "reads changed JSONL")
        bench.write_json(output / "proof.json", {
            "scope": "released-binary read defect reproduction; synthetic seed",
            "source_commit": "ad4212f562ca59864946b8620c1361f0933ee4a8",
            "binaries": {target: bench.file_record(getattr(args, target)) for target in BINARIES},
            "harness": bench.file_record(bench.__file__), "recipe": bench.file_record(__file__),
            "usage_supervisor": helper_receipt, "database": original_db, "jsonl": original_jsonl,
            "sqlite_master_roots": roots, "proof": proofs, "all_data_unchanged": True,
            "database_bytes_unchanged": byte_unchanged,
            "cli_import_qualified": False, "candidate_performance_qualified": False,
            "release_qualified": False})
        print(output / "proof.json")
    except BaseException as error:
        bench.write_json(output / "failure.json", {"error": str(error), "release_qualified": False})
        raise


if __name__ == "__main__":
    main()
