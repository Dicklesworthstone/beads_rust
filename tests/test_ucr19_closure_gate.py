#!/usr/bin/env python3
"""Unit and mutation-gate tests for scripts/qualify_ucr19_closure.py (UCR-19).

Runs completely offline using the repository's real Cargo.toml and Cargo.lock
(read-only) plus in-memory mutated lock/metadata fixtures. Never writes to or
mutates Cargo.lock, Cargo.toml, or any tracker database.
"""

from __future__ import annotations

import copy
import importlib.util
import json
import os
import subprocess
import sys
import tomllib
import unittest
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPOSITORY / "scripts" / "qualify_ucr19_closure.py"


def _load_qualifier():
    spec = importlib.util.spec_from_file_location("qualify_ucr19_closure", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


Q = _load_qualifier()


class Ucr19ClosureGateTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.lock_text = (REPOSITORY / "Cargo.lock").read_text(encoding="utf-8")
        cls.lock_data = tomllib.loads(cls.lock_text)
        cls.manifest_data = tomllib.loads(
            (REPOSITORY / "Cargo.toml").read_text(encoding="utf-8")
        )

    def test_clean_repo_bundled_closure_single_runtime_and_codec(self) -> None:
        graph = Q.build_graph_from_lock(
            self.lock_data, profile="bundled", manifest_data=self.manifest_data
        )
        report = Q.qualify_graph(
            graph, profile="bundled", manifest_data=self.manifest_data
        )

        self.assertEqual(report["status"], "passed")
        self.assertEqual(report["counts"]["failed"], 0)
        self.assertTrue(report["storage_closure"]["uniform"])
        self.assertEqual(report["storage_closure"]["versions"], ["0.5.1"])
        self.assertEqual(report["storage_closure"]["sources"], [Q.CRATES_IO_SOURCE])
        self.assertGreaterEqual(report["storage_closure"]["package_count"], 19)

        self.assertTrue(report["runtime_closure"]["single_asupersync_line"])
        self.assertEqual(len(report["runtime_closure"]["asupersync_packages"]), 1)
        asup = report["runtime_closure"]["asupersync_packages"][0]
        self.assertEqual(asup["version"], "0.6.2")
        self.assertEqual(asup["source"], Q.CRATES_IO_SOURCE)
        self.assertEqual(report["runtime_closure"]["competing_runtimes_normal"], [])

        self.assertTrue(report["raptorq_closure"]["single_codec_source"])
        self.assertEqual(
            [s["provider"] for s in report["raptorq_closure"]["sources"]],
            ["asupersync::raptorq (built-in)"],
        )

        # Honest UCR-42 bounded-stack pin report: fsqlite 0.5.1 still pulls stacker/psm.
        u42 = report["ucr42_bounded_stack"]
        self.assertEqual(u42["status"], "not_satisfied")
        self.assertTrue(u42["cc_build_path_via_stacker_or_psm"])
        self.assertTrue(any("fsqlite 0.5.1 -> stacker" in c for c in u42["chains"]))
        self.assertTrue(any("fsqlite-core 0.5.1 -> stacker" in c for c in u42["chains"]))
        self.assertTrue(any("psm" in c for c in u42["chains"]))

        # Open upstream gaps must be surfaced explicitly rather than hidden.
        gap_ids = {g["id"] for g in report["open_gaps"]}
        self.assertIn("UCR-42", gap_ids)
        self.assertIn("GOV.03-asupersync-selection", gap_ids)

        # Standalone host default feature remains preserved.
        self.assertTrue(report["host_usability"]["host_self_update_preserved"])

    def test_require_ucr42_fails_closed_with_stacker_and_psm_chains(self) -> None:
        graph = Q.build_graph_from_lock(
            self.lock_data, profile="bundled", manifest_data=self.manifest_data
        )
        report = Q.qualify_graph(
            graph,
            profile="bundled",
            require_ucr42=True,
            manifest_data=self.manifest_data,
        )
        self.assertEqual(report["status"], "failed")
        self.assertGreaterEqual(report["counts"]["failed"], 1)
        kinds = {v["kind"] for v in report["violations"]}
        self.assertIn("ucr42_bounded_stack_not_satisfied", kinds)

    def test_host_default_profile_documents_tokio_under_self_update(self) -> None:
        graph = Q.build_graph_from_lock(
            self.lock_data, profile="host-default", manifest_data=self.manifest_data
        )
        report = Q.qualify_graph(
            graph, profile="host-default", manifest_data=self.manifest_data
        )
        self.assertEqual(report["status"], "passed")
        competing = [
            p["name"] for p in report["runtime_closure"]["competing_runtimes_normal"]
        ]
        self.assertIn("tokio", competing)

    def test_mutation1_transitive_second_asupersync_version_fails_with_chain(self) -> None:
        mutated = Q.mutate_lock_add_transitive_runtime(
            self.lock_data,
            anchor_pkg="fsqlite-wal",
            helper_name="transitive-rt-bridge",
            extra_version="0.7.0",
        )
        graph = Q.build_graph_from_lock(
            mutated, profile="bundled", manifest_data=self.manifest_data
        )
        report = Q.qualify_graph(
            graph, profile="bundled", manifest_data=self.manifest_data
        )

        self.assertEqual(report["status"], "failed")
        self.assertFalse(report["runtime_closure"]["single_asupersync_line"])
        rt_violations = [
            v for v in report["violations"] if v["kind"] == "mixed_runtime_line"
        ]
        self.assertEqual(len(rt_violations), 1)
        chains = rt_violations[0]["chains"]
        self.assertTrue(
            any(
                "beads_rust 0.7.6 -> fsqlite-wal 0.5.1 -> transitive-rt-bridge 0.1.0 -> asupersync 0.7.0"
                in ch
                for ch in chains
            ),
            f"expected transitive chain in {chains}",
        )

    def test_mutation1b_same_version_different_source_asupersync_fails_with_chain(
        self,
    ) -> None:
        alt_src = "git+https://github.com/example/asupersync-fork.git#deadbeef"
        mutated = Q.mutate_lock_add_transitive_runtime(
            self.lock_data,
            anchor_pkg="fsqlite-pager",
            helper_name="transitive-git-rt",
            extra_version="0.6.2",
            extra_source=alt_src,
        )
        graph = Q.build_graph_from_lock(
            mutated, profile="bundled", manifest_data=self.manifest_data
        )
        report = Q.qualify_graph(
            graph, profile="bundled", manifest_data=self.manifest_data
        )

        self.assertEqual(report["status"], "failed")
        rt_violations = [
            v for v in report["violations"] if v["kind"] == "mixed_runtime_line"
        ]
        self.assertEqual(len(rt_violations), 1)
        chains = rt_violations[0]["chains"]
        self.assertTrue(
            any(
                f"transitive-git-rt 0.1.0 -> asupersync 0.6.2 ({alt_src})" in ch
                for ch in chains
            ),
            f"expected different-source chain in {chains}",
        )

    def test_mutation1c_transitive_tokio_in_bundled_profile_fails_with_chain(self) -> None:
        mutated = copy.deepcopy(self.lock_data)
        for pkg in mutated["package"]:
            if pkg["name"] == "fsqlite-vfs":
                pkg["dependencies"] = list(pkg.get("dependencies", [])) + [
                    "bundled-net-helper 0.1.0"
                ]
                break
        tokio_ver = next(
            p["version"] for p in mutated["package"] if p["name"] == "tokio"
        )
        mutated["package"].append(
            {
                "name": "bundled-net-helper",
                "version": "0.1.0",
                "source": Q.CRATES_IO_SOURCE,
                "dependencies": [f"tokio {tokio_ver}"],
            }
        )
        graph = Q.build_graph_from_lock(
            mutated, profile="bundled", manifest_data=self.manifest_data
        )
        report = Q.qualify_graph(
            graph, profile="bundled", manifest_data=self.manifest_data
        )
        self.assertEqual(report["status"], "failed")
        comp_violations = [
            v for v in report["violations"] if v["kind"] == "competing_async_runtime"
        ]
        self.assertEqual(len(comp_violations), 1)
        self.assertTrue(
            any(
                f"fsqlite-vfs 0.5.1 -> bundled-net-helper 0.1.0 -> tokio {tokio_ver}"
                in ch
                for ch in comp_violations[0]["chains"]
            )
        )

    def test_mutation2_transitive_second_raptorq_codec_fails_with_chain(self) -> None:
        mutated = Q.mutate_lock_add_transitive_codec(
            self.lock_data,
            anchor_pkg="fsqlite-wal",
            helper_name="transitive-fec-shim",
            codec_name="raptorq",
            codec_version="2.0.0",
        )
        graph = Q.build_graph_from_lock(
            mutated, profile="bundled", manifest_data=self.manifest_data
        )
        report = Q.qualify_graph(
            graph, profile="bundled", manifest_data=self.manifest_data
        )

        self.assertEqual(report["status"], "failed")
        self.assertFalse(report["raptorq_closure"]["single_codec_source"])
        codec_violations = [
            v for v in report["violations"] if v["kind"] == "mixed_codec_source"
        ]
        self.assertEqual(len(codec_violations), 1)
        self.assertTrue(
            any(
                "beads_rust 0.7.6 -> fsqlite-wal 0.5.1 -> transitive-fec-shim 0.1.0 -> raptorq 2.0.0"
                in ch
                for ch in codec_violations[0]["chains"]
            ),
            f"expected transitive codec chain in {codec_violations[0]['chains']}",
        )

    def test_mutation2b_aliased_raptorq_codec_in_metadata_fails_with_chain(self) -> None:
        # Synthetic cargo-metadata graph where a renamed dependency (`name="raptorq"`)
        # hides a distinct codec crate (`alt-fec-codec 0.3.0`) behind an alias.
        src = Q.CRATES_IO_SOURCE
        root_id = "path+file:///repo#beads_rust@0.7.6"
        fsq_id = f"{src}#fsqlite@0.5.1"
        asup_id = f"{src}#asupersync@0.6.2"
        shim_id = f"{src}#wal-fec-shim@0.1.0"
        alias_codec_id = f"{src}#alt-fec-codec@0.3.0"
        meta = {
            "packages": [
                {"id": root_id, "name": "beads_rust", "version": "0.7.6", "source": None},
                {"id": fsq_id, "name": "fsqlite", "version": "0.5.1", "source": src},
                {"id": asup_id, "name": "asupersync", "version": "0.6.2", "source": src},
                {"id": shim_id, "name": "wal-fec-shim", "version": "0.1.0", "source": src},
                {
                    "id": alias_codec_id,
                    "name": "alt-fec-codec",
                    "version": "0.3.0",
                    "source": src,
                },
            ],
            "resolve": {
                "root": root_id,
                "nodes": [
                    {
                        "id": root_id,
                        "features": [],
                        "deps": [
                            {"name": "fsqlite", "pkg": fsq_id, "dep_kinds": [{"kind": None}]},
                            {"name": "asupersync", "pkg": asup_id, "dep_kinds": [{"kind": None}]},
                        ],
                    },
                    {
                        "id": fsq_id,
                        "features": ["native"],
                        "deps": [
                            {"name": "asupersync", "pkg": asup_id, "dep_kinds": [{"kind": None}]},
                            {"name": "wal_fec_shim", "pkg": shim_id, "dep_kinds": [{"kind": None}]},
                        ],
                    },
                    {"id": asup_id, "features": [], "deps": []},
                    {
                        "id": shim_id,
                        "features": [],
                        "deps": [
                            {
                                "name": "raptorq",
                                "pkg": alias_codec_id,
                                "dep_kinds": [{"kind": None}],
                            }
                        ],
                    },
                    {"id": alias_codec_id, "features": [], "deps": []},
                ],
            },
        }
        graph = Q.build_graph_from_metadata(meta)
        report = Q.qualify_graph(graph, profile="bundled")
        self.assertEqual(report["status"], "failed")
        codec_violations = [
            v for v in report["violations"] if v["kind"] == "mixed_codec_source"
        ]
        self.assertEqual(len(codec_violations), 1)
        self.assertTrue(
            any(
                "wal-fec-shim 0.1.0 -> alt-fec-codec 0.3.0" in ch
                and "[alias=raptorq]" in ch
                for ch in codec_violations[0]["chains"]
            ),
            f"expected aliased codec chain in {codec_violations[0]['chains']}",
        )

    def test_mutation3_mixed_fsqlite_family_fails_with_chain(self) -> None:
        mutated = copy.deepcopy(self.lock_data)
        for pkg in mutated["package"]:
            if pkg["name"] == "fsqlite-pager":
                pkg["version"] = "0.5.0"
                break
        graph = Q.build_graph_from_lock(
            mutated, profile="bundled", manifest_data=self.manifest_data
        )
        report = Q.qualify_graph(
            graph, profile="bundled", manifest_data=self.manifest_data
        )
        self.assertEqual(report["status"], "failed")
        kinds = {v["kind"] for v in report["violations"]}
        self.assertIn("mixed_storage_family", kinds)

    def test_expected_asupersync_version_gate(self) -> None:
        graph = Q.build_graph_from_lock(
            self.lock_data, profile="bundled", manifest_data=self.manifest_data
        )
        ok_report = Q.qualify_graph(
            graph,
            profile="bundled",
            expected_asupersync_version="0.6.2",
            manifest_data=self.manifest_data,
        )
        self.assertEqual(ok_report["status"], "passed")

        bad_report = Q.qualify_graph(
            graph,
            profile="bundled",
            expected_asupersync_version="0.7.0",
            manifest_data=self.manifest_data,
        )
        self.assertEqual(bad_report["status"], "failed")
        self.assertTrue(
            any(v["kind"] == "mixed_runtime_line" for v in bad_report["violations"])
        )

    def test_cli_verify_mutations_json_and_lock_unchanged(self) -> None:
        env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
        proc = subprocess.run(
            [
                sys.executable,
                str(SCRIPT_PATH),
                "--repo",
                str(REPOSITORY),
                "--profile",
                "bundled",
                "--verify-mutations",
                "--json",
            ],
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        payload = json.loads(proc.stdout)
        self.assertEqual(payload["status"], "passed")
        self.assertEqual(payload["counts"]["failed"], 0)
        self.assertGreaterEqual(payload["counts"]["passed"], 7)
        self.assertGreaterEqual(payload["counts"]["unrun"], 1)
        self.assertGreaterEqual(payload["counts"]["blocked_upstream"], 1)
        self.assertTrue(payload["mutations"]["transitive_second_runtime"]["detected"])
        self.assertTrue(payload["mutations"]["transitive_second_codec"]["detected"])
        self.assertTrue(
            payload["mutations"]["transitive_second_runtime"]["transitive_chains"]
        )
        self.assertTrue(
            payload["mutations"]["transitive_second_codec"]["transitive_chains"]
        )
        # Live Cargo.lock must remain byte-for-byte untouched.
        self.assertEqual(
            (REPOSITORY / "Cargo.lock").read_text(encoding="utf-8"), self.lock_text
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
