#!/usr/bin/env python3
"""FrankenOS UCR-19 storage and runtime closure qualifier for beads_rust.

Deterministic, offline-capable (when given Cargo.lock and/or pre-generated
`cargo metadata --locked --format-version 1` JSON) audit tool that:

1. Resolves and reports the bundled `br` storage (`fsqlite*`), runtime
   (`asupersync`), and RaptorQ codec closure: exact package sources,
   versions/revisions, checksums, and unified Cargo features.
2. Verifies single-line `asupersync` resolution, uniform `fsqlite` family
   versioning, absence of competing async runtimes in bundled profiles
   (`--no-default-features` and `--no-default-features --features mcp`),
   and single RaptorQ codec source (`asupersync::raptorq`) with zero
   competing external or aliased RaptorQ/FEC crates.
3. Audits the storage pin for UCR-42 bounded-stack status (checking whether
   `fsqlite*` still pulls `stacker`, `psm`, or their `cc` build path in
   normal or build dependencies) and reports open upstream gaps honestly.
4. Optionally compares the clean closure against two independent in-memory
   mutations (`--verify-mutations`) that inject a second runtime line and a
   second RaptorQ codec source behind transitive dependencies, proving both
   fail closed with exact transitive dependency chains without touching the
   live repository or any active tracker.

Exit codes:
  0 = requested qualification checks passed (any non-gating open upstream gaps
      are still reported explicitly in `open_gaps`)
  1 = closure policy violation detected (or mutation check failed)
  2 = invalid arguments or unavailable input evidence
"""

from __future__ import annotations

import argparse
import copy
import json
import os
import re
import subprocess
import sys
import tomllib
from collections import defaultdict, deque
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

SCHEMA = "br.ucr19-closure-qualification.v1"
CRATES_IO_SOURCE = "registry+https://github.com/rust-lang/crates.io-index"
ROOT_PACKAGE_NAME = "beads_rust"

# Competing async runtimes forbidden in bundled image profiles.
COMPETING_RUNTIMES = frozenset(
    {
        "tokio",
        "async-std",
        "smol",
        "glommio",
        "monoio",
        "compio",
        "embassy-executor",
        "async-global-executor",
    }
)

# External RaptorQ / fountain / erasure codec crates that would introduce a
# second FEC/RaptorQ codec alongside `asupersync::raptorq`.
COMPETING_CODEC_EXACT = frozenset(
    {
        "raptorq",
        "raptorq-codec",
        "wirehair",
        "reed-solomon-erasure",
        "reed-solomon-simd",
        "reed-solomon-novelpoly",
        "fountaincode",
        "fountain-codes",
        "luby-transform",
        "lt-code",
        "openfec",
        "openfec-sys",
    }
)
COMPETING_CODEC_PATTERN = re.compile(
    r"(^raptorq($|-)|-raptorq$|^raptor-code|^wirehair($|-)|^openfec($|-))"
)

# Host-only optional crates (excluded from bundled `--no-default-features`
# builds) and target-specific wasm32 edges present in an unfiltered Cargo.lock.
HOST_OPTIONAL_ROOT_EDGES = frozenset({"self_update", "self-replace"})
WASM_ONLY_BRIDGES = frozenset({"wasm-bindgen-futures"})

PROFILE_CARGO_FLAGS: dict[str, list[str]] = {
    "bundled": ["--no-default-features"],
    "bundled-mcp": ["--no-default-features", "--features", "mcp"],
    "host-default": [],
    "all-features": ["--all-features"],
}


@dataclass(frozen=True)
class PackageNode:
    """Normalized package record from either Cargo.lock or cargo metadata."""

    pkg_id: str
    name: str
    version: str
    source: str | None
    checksum: str | None = None
    features: tuple[str, ...] = ()

    def label(self) -> str:
        src = self.source or "path/local"
        return f"{self.name} {self.version} ({src})"

    def short_label(self) -> str:
        return f"{self.name} {self.version}"

    def to_dict(self) -> dict[str, Any]:
        return {
            "id": self.pkg_id,
            "name": self.name,
            "version": self.version,
            "source": self.source,
            "checksum": self.checksum,
            "features": list(self.features),
        }


@dataclass(frozen=True)
class DepEdge:
    """Directed dependency edge in the resolved graph."""

    target_id: str
    kind: str = "normal"  # "normal" | "build" | "dev"
    dep_name: str | None = None  # crate rename/alias if known from cargo metadata


@dataclass
class DependencyGraph:
    """Normalized dependency graph supporting both Cargo.lock and cargo metadata."""

    origin: str  # "cargo_lock" | "cargo_metadata"
    root_id: str
    nodes: dict[str, PackageNode]
    edges: dict[str, list[DepEdge]] = field(default_factory=dict)
    normal_active: set[str] = field(default_factory=set)
    build_active: set[str] = field(default_factory=set)


def _is_fsqlite_member(name: str) -> bool:
    return name == "fsqlite" or name.startswith("fsqlite-")


def _is_competing_codec_name(name: str) -> bool:
    low = name.lower()
    return low in COMPETING_CODEC_EXACT or bool(COMPETING_CODEC_PATTERN.search(low))


def _is_raptorq_alias(dep_name: str | None) -> bool:
    if not dep_name:
        return False
    low = dep_name.lower().replace("_", "-")
    return "raptorq" in low or low in COMPETING_CODEC_EXACT


def _make_lock_pkg_id(pkg: dict[str, Any], index: int) -> str:
    source = pkg.get("source") or "path"
    return f"{source}#{pkg['name']}@{pkg['version']}#{index}"


def _resolve_lock_dep_targets(
    dep_spec: str, by_name: dict[str, list[str]], nodes: dict[str, PackageNode]
) -> list[str]:
    """Resolve a Cargo.lock dependency string (`name`, `name ver`, `name ver (src)`)."""
    parts = dep_spec.split()
    if not parts:
        return []
    dep_name = parts[0]
    candidates = by_name.get(dep_name, [])
    if len(parts) == 1:
        return list(candidates)
    dep_version = parts[1]
    version_matches = [cid for cid in candidates if nodes[cid].version == dep_version]
    if len(parts) >= 3 and parts[2].startswith("(") and parts[-1].endswith(")"):
        dep_source = " ".join(parts[2:])[1:-1]
        source_matches = [
            cid for cid in version_matches if (nodes[cid].source or "") == dep_source
        ]
        if source_matches:
            return source_matches
    return version_matches


def build_graph_from_lock(
    lock_data: dict[str, Any],
    *,
    profile: str = "bundled",
    manifest_data: dict[str, Any] | None = None,
) -> DependencyGraph:
    """Build a normalized DependencyGraph from parsed Cargo.lock data."""
    raw_packages = lock_data.get("package", [])
    if not isinstance(raw_packages, list) or not raw_packages:
        raise ValueError("Cargo.lock contains no [[package]] entries")

    nodes: dict[str, PackageNode] = {}
    by_name: dict[str, list[str]] = defaultdict(list)
    raw_by_id: dict[str, dict[str, Any]] = {}

    for idx, pkg in enumerate(raw_packages):
        pkg_id = _make_lock_pkg_id(pkg, idx)
        node = PackageNode(
            pkg_id=pkg_id,
            name=pkg["name"],
            version=pkg["version"],
            source=pkg.get("source"),
            checksum=pkg.get("checksum"),
            features=(),
        )
        nodes[pkg_id] = node
        by_name[node.name].append(pkg_id)
        raw_by_id[pkg_id] = pkg

    root_candidates = by_name.get(ROOT_PACKAGE_NAME, [])
    if len(root_candidates) != 1:
        raise ValueError(
            f"expected exactly 1 root '{ROOT_PACKAGE_NAME}' package in Cargo.lock, "
            f"found {len(root_candidates)}"
        )
    root_id = root_candidates[0]

    # Collect manifest dev-only dependency names so unfiltered Cargo.lock walks
    # can avoid attributing dev-dependencies as runtime normal dependencies.
    dev_only_root_names: set[str] = set()
    build_only_root_names: set[str] = set()
    if manifest_data:
        normal_names = set(manifest_data.get("dependencies", {}).keys())
        for target_cfg in manifest_data.get("target", {}).values():
            if isinstance(target_cfg, dict):
                normal_names.update(target_cfg.get("dependencies", {}).keys())
        dev_names = set(manifest_data.get("dev-dependencies", {}).keys())
        build_names = set(manifest_data.get("build-dependencies", {}).keys())
        dev_only_root_names = dev_names - normal_names
        build_only_root_names = build_names - normal_names

    # Determine which optional root deps are inactive for the chosen profile.
    excluded_root_deps: set[str] = set()
    if profile == "bundled":
        excluded_root_deps.update(HOST_OPTIONAL_ROOT_EDGES)
        excluded_root_deps.add("fastmcp-rust")
    elif profile == "bundled-mcp":
        excluded_root_deps.update(HOST_OPTIONAL_ROOT_EDGES)
    elif profile == "host-default":
        excluded_root_deps.add("fastmcp-rust")

    edges: dict[str, list[DepEdge]] = defaultdict(list)
    for pid, pkg in raw_by_id.items():
        for dep_spec in pkg.get("dependencies", []):
            targets = _resolve_lock_dep_targets(dep_spec, by_name, nodes)
            for tid in targets:
                tname = nodes[tid].name
                kind = "normal"
                if pid == root_id:
                    if tname in excluded_root_deps:
                        continue
                    if tname in dev_only_root_names:
                        kind = "dev"
                    elif tname in build_only_root_names:
                        kind = "build"
                # In bundled native profiles, Cargo.lock still lists target-gated
                # wasm32 edges (`asupersync -> wasm-bindgen-futures`). Exclude
                # wasm32-only edges when resolving native bundled profiles from lock.
                if (
                    profile in {"bundled", "bundled-mcp"}
                    and nodes[pid].name == "asupersync"
                    and tname in WASM_ONLY_BRIDGES
                ):
                    continue
                if tname == "cc":
                    kind = "build"
                edges[pid].append(DepEdge(target_id=tid, kind=kind))

    graph = DependencyGraph(
        origin="cargo_lock",
        root_id=root_id,
        nodes=nodes,
        edges=dict(edges),
    )
    _compute_active_sets(graph)
    return graph


def build_graph_from_metadata(
    meta: dict[str, Any],
    *,
    lock_data: dict[str, Any] | None = None,
) -> DependencyGraph:
    """Build a normalized DependencyGraph from `cargo metadata --format-version 1`."""
    resolve = meta.get("resolve")
    if not isinstance(resolve, dict) or not resolve.get("root"):
        raise ValueError("cargo metadata is missing resolve.root")

    checksum_lookup: dict[tuple[str, str, str | None], str] = {}
    if lock_data:
        for pkg in lock_data.get("package", []):
            if pkg.get("checksum"):
                checksum_lookup[(pkg["name"], pkg["version"], pkg.get("source"))] = pkg[
                    "checksum"
                ]

    resolve_nodes = {n["id"]: n for n in resolve.get("nodes", [])}
    nodes: dict[str, PackageNode] = {}
    for pkg in meta.get("packages", []):
        pid = pkg["id"]
        rnode = resolve_nodes.get(pid, {})
        feats = tuple(sorted(rnode.get("features", [])))
        src = pkg.get("source")
        checksum = checksum_lookup.get((pkg["name"], pkg["version"], src))
        nodes[pid] = PackageNode(
            pkg_id=pid,
            name=pkg["name"],
            version=pkg["version"],
            source=src,
            checksum=checksum,
            features=feats,
        )

    edges: dict[str, list[DepEdge]] = defaultdict(list)
    for nid, rnode in resolve_nodes.items():
        for dep in rnode.get("deps", []):
            tid = dep["pkg"]
            dep_alias = dep.get("name")
            dkinds = [dk.get("kind") for dk in dep.get("dep_kinds", [])]
            if not dkinds:
                dkinds = [None]
            seen_kinds: set[str] = set()
            for dk in dkinds:
                kind = "normal" if dk is None else str(dk)
                if kind in seen_kinds:
                    continue
                seen_kinds.add(kind)
                edges[nid].append(
                    DepEdge(target_id=tid, kind=kind, dep_name=dep_alias)
                )

    root_id = resolve["root"]
    if root_id not in nodes:
        raise ValueError(f"resolve.root '{root_id}' not found in metadata packages")

    graph = DependencyGraph(
        origin="cargo_metadata",
        root_id=root_id,
        nodes=nodes,
        edges=dict(edges),
    )
    _compute_active_sets(graph)
    return graph


def _compute_active_sets(graph: DependencyGraph) -> None:
    """Compute reachable normal vs build package sets from root (excluding dev)."""
    normal_active: set[str] = set()
    build_active: set[str] = set()
    seen: set[tuple[str, str]] = set()
    stack: list[tuple[str, str]] = [(graph.root_id, "normal")]

    while stack:
        nid, role = stack.pop()
        if (nid, role) in seen or nid not in graph.nodes:
            continue
        seen.add((nid, role))
        if role == "normal":
            normal_active.add(nid)
        else:
            build_active.add(nid)
        for edge in graph.edges.get(nid, []):
            if edge.kind == "dev":
                continue
            if edge.kind == "build":
                stack.append((edge.target_id, "build"))
            elif edge.kind == "normal":
                stack.append((edge.target_id, role))

    graph.normal_active = normal_active
    graph.build_active = build_active


def find_chains(
    graph: DependencyGraph,
    target_id: str,
    *,
    include_build: bool = True,
    max_chains: int = 4,
) -> list[list[str]]:
    """Find shortest and distinct transitive dependency chains from root to target_id."""
    if target_id == graph.root_id:
        return [[graph.nodes[graph.root_id].label()]]

    allowed_kinds = {"normal", "build"} if include_build else {"normal"}
    results: list[list[str]] = []
    queue: deque[list[str]] = deque([[graph.root_id]])
    visited_depth: dict[str, int] = {graph.root_id: 0}

    while queue and len(results) < max_chains:
        path = queue.popleft()
        cur = path[-1]
        for edge in graph.edges.get(cur, []):
            if edge.kind not in allowed_kinds:
                continue
            nxt = edge.target_id
            if nxt in path or nxt not in graph.nodes:
                continue
            new_path = path + [nxt]
            if nxt == target_id:
                formatted = []
                for i, pid in enumerate(new_path):
                    node = graph.nodes[pid]
                    if i == len(new_path) - 1:
                        suffix = ""
                        if edge.dep_name and edge.dep_name.replace("_", "-") != node.name.replace(
                            "_", "-"
                        ):
                            suffix = f" [alias={edge.dep_name}]"
                        formatted.append(f"{node.label()}{suffix}")
                    else:
                        formatted.append(node.short_label())
                if formatted not in results:
                    results.append(formatted)
                if len(results) >= max_chains:
                    break
                continue
            depth = len(new_path)
            # Allow visiting a node at equal shortest depth to capture distinct
            # parallel chains (e.g. both `fsqlite -> stacker` and `fsqlite-core -> stacker`).
            prev = visited_depth.get(nxt)
            if prev is None or depth <= prev:
                visited_depth[nxt] = depth
                queue.append(new_path)

    return results


def _format_chain(chain: list[str]) -> str:
    return " -> ".join(chain)


def qualify_graph(
    graph: DependencyGraph,
    *,
    profile: str = "bundled",
    target: str | None = None,
    expected_asupersync_version: str | None = None,
    expected_asupersync_source: str = CRATES_IO_SOURCE,
    require_ucr42: bool = False,
    manifest_data: dict[str, Any] | None = None,
    revision: str | None = None,
    command: str | None = None,
) -> dict[str, Any]:
    """Qualify a resolved graph for FrankenOS UCR-19 and return a structured report."""
    active_all = graph.normal_active | graph.build_active
    violations: list[dict[str, Any]] = []
    open_gaps: list[dict[str, Any]] = []
    checks: list[dict[str, Any]] = []

    def add_check(
        name: str, status: str, detail: str, chains: list[str] | None = None
    ) -> None:
        entry: dict[str, Any] = {"name": name, "status": status, "detail": detail}
        if chains:
            entry["chains"] = chains
        checks.append(entry)

    # 1. Inspect fsqlite storage family uniformity
    fsqlite_nodes = sorted(
        (graph.nodes[pid] for pid in active_all if _is_fsqlite_member(graph.nodes[pid].name)),
        key=lambda n: (n.name, n.version, n.source or ""),
    )
    fsqlite_versions = sorted({n.version for n in fsqlite_nodes})
    fsqlite_sources = sorted({n.source or "path/local" for n in fsqlite_nodes})
    fsqlite_by_name: dict[str, list[PackageNode]] = defaultdict(list)
    for node in fsqlite_nodes:
        fsqlite_by_name[node.name].append(node)
    dup_fsqlite = {k: v for k, v in fsqlite_by_name.items() if len(v) > 1}

    fsqlite_ok = (
        len(fsqlite_nodes) > 0
        and len(fsqlite_versions) == 1
        and fsqlite_sources == [CRATES_IO_SOURCE]
        and not dup_fsqlite
    )
    if fsqlite_ok:
        add_check(
            "fsqlite_family_uniformity",
            "passed",
            f"{len(fsqlite_nodes)} fsqlite* crates uniformly pinned at {fsqlite_versions[0]} ({CRATES_IO_SOURCE})",
        )
    else:
        bad_chains: list[str] = []
        primary_ver = fsqlite_by_name.get("fsqlite", fsqlite_nodes[:1])[0].version if fsqlite_nodes else None
        for node in fsqlite_nodes:
            if (
                node.version != primary_ver
                or node.source != CRATES_IO_SOURCE
                or node.name in dup_fsqlite
            ):
                for ch in find_chains(graph, node.pkg_id):
                    bad_chains.append(_format_chain(ch))
        detail = (
            f"mixed/non-uniform fsqlite family: versions={fsqlite_versions}, "
            f"sources={fsqlite_sources}, duplicates={sorted(dup_fsqlite)}"
        )
        add_check("fsqlite_family_uniformity", "failed", detail, bad_chains)
        violations.append(
            {
                "kind": "mixed_storage_family",
                "detail": detail,
                "chains": bad_chains,
            }
        )

    # 2. Inspect single asupersync runtime line
    asupersync_nodes = sorted(
        (graph.nodes[pid] for pid in active_all if graph.nodes[pid].name == "asupersync"),
        key=lambda n: (n.version, n.source or "", n.pkg_id),
    )
    asupersync_versions = sorted({n.version for n in asupersync_nodes})
    asupersync_sources = sorted({n.source or "path/local" for n in asupersync_nodes})
    asupersync_identities = sorted(
        {(n.version, n.source or "path/local", n.checksum) for n in asupersync_nodes}
    )

    asupersync_consumers = sorted(
        {
            graph.nodes[pid].short_label()
            for pid in active_all
            for edge in graph.edges.get(pid, [])
            if edge.kind != "dev" and graph.nodes[edge.target_id].name == "asupersync"
        }
    )

    # Also detect any dependency alias named `asupersync` pointing to a distinct package!
    aliased_asupersync_edges: list[tuple[str, DepEdge, PackageNode]] = []
    for pid in active_all:
        for edge in graph.edges.get(pid, []):
            if edge.kind == "dev":
                continue
            target_node = graph.nodes.get(edge.target_id)
            if (
                target_node is not None
                and edge.dep_name == "asupersync"
                and target_node.name != "asupersync"
            ):
                aliased_asupersync_edges.append((pid, edge, target_node))

    runtime_line_ok = (
        len(asupersync_nodes) == 1
        and len(asupersync_identities) == 1
        and not aliased_asupersync_edges
        and (
            expected_asupersync_source is None
            or asupersync_nodes[0].source == expected_asupersync_source
        )
        and (
            expected_asupersync_version is None
            or asupersync_nodes[0].version == expected_asupersync_version
        )
    )
    if runtime_line_ok:
        single = asupersync_nodes[0]
        add_check(
            "single_asupersync_runtime_line",
            "passed",
            f"single asupersync line {single.version} ({single.source}) shared by {len(asupersync_consumers)} crates",
        )
    else:
        chains: list[str] = []
        for node in asupersync_nodes:
            for ch in find_chains(graph, node.pkg_id):
                chains.append(_format_chain(ch))
        for _pid, _edge, target_node in aliased_asupersync_edges:
            for ch in find_chains(graph, target_node.pkg_id):
                chains.append(_format_chain(ch))
        detail = (
            f"asupersync runtime line check failed: resolved="
            f"{[n.label() for n in asupersync_nodes]}, "
            f"expected_version={expected_asupersync_version or 'any-single'}, "
            f"expected_source={expected_asupersync_source}"
        )
        if aliased_asupersync_edges:
            detail += f", aliased={[t.label() for _, _, t in aliased_asupersync_edges]}"
        add_check("single_asupersync_runtime_line", "failed", detail, chains)
        violations.append(
            {
                "kind": "mixed_runtime_line",
                "detail": detail,
                "chains": chains,
            }
        )

    # 3. Inspect competing async runtimes in active normal dependencies
    competing_normal = sorted(
        (
            graph.nodes[pid]
            for pid in graph.normal_active
            if graph.nodes[pid].name in COMPETING_RUNTIMES
        ),
        key=lambda n: (n.name, n.version),
    )
    if profile in {"bundled", "bundled-mcp"}:
        if not competing_normal:
            add_check(
                "no_competing_async_runtime_in_bundled_profile",
                "passed",
                f"zero competing async runtimes in {profile} normal closure",
            )
        else:
            chains = []
            for node in competing_normal:
                for ch in find_chains(graph, node.pkg_id, include_build=False):
                    chains.append(_format_chain(ch))
            detail = (
                f"competing async runtime(s) present in {profile} profile: "
                f"{[n.label() for n in competing_normal]}"
            )
            add_check(
                "no_competing_async_runtime_in_bundled_profile",
                "failed",
                detail,
                chains,
            )
            violations.append(
                {
                    "kind": "competing_async_runtime",
                    "detail": detail,
                    "chains": chains,
                }
            )
    else:
        chains = []
        for node in competing_normal:
            for ch in find_chains(graph, node.pkg_id, include_build=False):
                chains.append(_format_chain(ch))
        add_check(
            "host_profile_runtime_isolation_note",
            "passed",
            (
                f"host profile '{profile}' intentionally retains optional self_update "
                f"dependencies ({[n.short_label() for n in competing_normal]}); "
                f"bundled image admission must use --no-default-features"
            ),
            chains,
        )

    # 4. Inspect RaptorQ / FEC codec single-source closure
    competing_codecs = sorted(
        (
            graph.nodes[pid]
            for pid in active_all
            if _is_competing_codec_name(graph.nodes[pid].name)
        ),
        key=lambda n: (n.name, n.version, n.source or ""),
    )
    aliased_codec_hits: list[tuple[str, DepEdge, PackageNode]] = []
    for pid in active_all:
        for edge in graph.edges.get(pid, []):
            if edge.kind == "dev":
                continue
            target_node = graph.nodes.get(edge.target_id)
            if target_node is None:
                continue
            if _is_raptorq_alias(edge.dep_name) and target_node.name != "asupersync":
                aliased_codec_hits.append((pid, edge, target_node))

    raptorq_sources: list[dict[str, Any]] = []
    for node in asupersync_nodes:
        raptorq_sources.append(
            {
                "provider": "asupersync::raptorq (built-in)",
                "package": node.to_dict(),
            }
        )
    for node in competing_codecs:
        raptorq_sources.append(
            {
                "provider": "external_codec_crate",
                "package": node.to_dict(),
            }
        )
    for _pid, edge, node in aliased_codec_hits:
        raptorq_sources.append(
            {
                "provider": f"aliased_codec_dep:{edge.dep_name}",
                "package": node.to_dict(),
            }
        )

    codec_ok = (
        len(asupersync_nodes) == 1
        and not competing_codecs
        and not aliased_codec_hits
    )
    if codec_ok:
        single = asupersync_nodes[0]
        add_check(
            "single_raptorq_codec_source",
            "passed",
            (
                f"single RaptorQ codec source: built-in asupersync::raptorq from "
                f"asupersync {single.version} ({single.source}); zero external/aliased codec crates"
            ),
        )
    else:
        chains = []
        for node in competing_codecs:
            for ch in find_chains(graph, node.pkg_id):
                chains.append(_format_chain(ch))
        for _pid, _edge, node in aliased_codec_hits:
            for ch in find_chains(graph, node.pkg_id):
                chains.append(_format_chain(ch))
        if len(asupersync_nodes) != 1:
            for node in asupersync_nodes:
                for ch in find_chains(graph, node.pkg_id):
                    chains.append(_format_chain(ch))
        detail = (
            f"mixed/competing RaptorQ codec source detected: "
            f"asupersync_instances={[n.label() for n in asupersync_nodes]}, "
            f"external_codecs={[n.label() for n in competing_codecs]}, "
            f"aliased_codecs={[f'{e.dep_name}->{n.label()}' for _, e, n in aliased_codec_hits]}"
        )
        add_check("single_raptorq_codec_source", "failed", detail, chains)
        violations.append(
            {
                "kind": "mixed_codec_source",
                "detail": detail,
                "chains": chains,
            }
        )

    # 5. Audit UCR-42 bounded-stack storage pin (stacker / psm / cc via fsqlite*)
    stacker_nodes = [
        graph.nodes[pid] for pid in active_all if graph.nodes[pid].name == "stacker"
    ]
    psm_nodes = [
        graph.nodes[pid] for pid in active_all if graph.nodes[pid].name == "psm"
    ]
    ucr42_chains: list[str] = []
    fsqlite_pulls_stacker_or_psm = False
    for node in stacker_nodes + psm_nodes:
        for ch in find_chains(graph, node.pkg_id, include_build=True, max_chains=6):
            formatted = _format_chain(ch)
            ucr42_chains.append(formatted)
            if any(seg.startswith("fsqlite") for seg in ch):
                fsqlite_pulls_stacker_or_psm = True

    cc_via_stacker_psm = False
    for pid in active_all:
        if graph.nodes[pid].name in {"stacker", "psm"}:
            for edge in graph.edges.get(pid, []):
                if graph.nodes.get(edge.target_id, PackageNode("", "", "", None)).name == "cc":
                    cc_via_stacker_psm = True

    ucr42_satisfied = not fsqlite_pulls_stacker_or_psm and not stacker_nodes and not psm_nodes
    ucr42_report: dict[str, Any] = {
        "status": "satisfied" if ucr42_satisfied else "not_satisfied",
        "required": require_ucr42,
        "fsqlite_version": fsqlite_versions[0] if len(fsqlite_versions) == 1 else fsqlite_versions,
        "stacker_packages": [n.to_dict() for n in stacker_nodes],
        "psm_packages": [n.to_dict() for n in psm_nodes],
        "cc_build_path_via_stacker_or_psm": cc_via_stacker_psm,
        "chains": ucr42_chains,
        "upstream_tracker": "Dicklesworthstone/frankensqlite#547",
    }

    if ucr42_satisfied:
        add_check(
            "ucr42_bounded_stack_storage_pin",
            "passed",
            "storage pin has zero stacker/psm dependencies in normal or build closure",
        )
    else:
        detail = (
            f"storage pin fsqlite {ucr42_report['fsqlite_version']} still pulls "
            f"stacker/psm (cc_build_path={cc_via_stacker_psm}); blocked on upstream "
            f"frankensqlite#547 (UCR-42)"
        )
        open_gaps.append(
            {
                "id": "UCR-42",
                "upstream": "Dicklesworthstone/frankensqlite#547",
                "detail": detail,
                "chains": ucr42_chains,
            }
        )
        if require_ucr42:
            add_check("ucr42_bounded_stack_storage_pin", "failed", detail, ucr42_chains)
            violations.append(
                {
                    "kind": "ucr42_bounded_stack_not_satisfied",
                    "detail": detail,
                    "chains": ucr42_chains,
                }
            )
        else:
            add_check(
                "ucr42_bounded_stack_storage_pin",
                "blocked_upstream",
                detail,
                ucr42_chains,
            )

    # Check whether unified Cargo feature resolution was inspected (cargo metadata vs lock-only).
    if graph.origin == "cargo_metadata":
        asup_feats = list(asupersync_nodes[0].features) if len(asupersync_nodes) == 1 else []
        fsq_root = fsqlite_by_name.get("fsqlite", [])
        fsq_feats = list(fsq_root[0].features) if len(fsq_root) == 1 else []
        add_check(
            "unified_feature_resolution",
            "passed",
            f"cargo metadata unified features inspected: asupersync={asup_feats}, fsqlite={fsq_feats}",
        )
    else:
        add_check(
            "unified_feature_resolution",
            "unrun",
            "Cargo.lock does not encode Cargo feature sets; pass --metadata or --run-cargo-metadata to inspect unified features",
        )

    # Check GOV.03 canonical cross-suite runtime selection if supplied, else report unrun honestly.
    if expected_asupersync_version is None:
        asup_desc = asupersync_nodes[0].label() if len(asupersync_nodes) == 1 else "non-unique"
        gap_detail = (
            f"beads_rust resolves {asup_desc} shared with fsqlite {ucr42_report['fsqlite_version']} "
            f"and fastmcp-rust 0.14.0; pass --expected-asupersync-version once GOV.03 "
            f"publishes its canonical cross-suite pin"
        )
        open_gaps.append(
            {
                "id": "GOV.03-asupersync-selection",
                "upstream": "Dicklesworthstone/asupersync#97",
                "detail": gap_detail,
            }
        )
        add_check("gov03_expected_asupersync_pin", "unrun", gap_detail)
    else:
        matched = (
            len(asupersync_nodes) == 1
            and asupersync_nodes[0].version == expected_asupersync_version
            and (
                expected_asupersync_source is None
                or asupersync_nodes[0].source == expected_asupersync_source
            )
        )
        add_check(
            "gov03_expected_asupersync_pin",
            "passed" if matched else "failed",
            (
                f"resolved asupersync matches GOV.03 pin {expected_asupersync_version} ({expected_asupersync_source})"
                if matched
                else f"resolved {[n.label() for n in asupersync_nodes]} does not match GOV.03 pin {expected_asupersync_version} ({expected_asupersync_source})"
            ),
        )

    # Host usability check: verify default feature keeps standalone host `self_update` available
    host_usability: dict[str, Any] = {"verified": False}
    if manifest_data is not None:
        default_feats = manifest_data.get("features", {}).get("default", [])
        has_self_update = "self_update" in default_feats
        host_usability = {
            "verified": True,
            "default_features": default_feats,
            "host_self_update_preserved": has_self_update,
            "bundled_profile_flags": PROFILE_CARGO_FLAGS.get(profile, []),
        }
        if has_self_update:
            add_check(
                "host_tool_independent_usability",
                "passed",
                f"default features {default_feats} preserve standalone host CLI while bundled profile uses --no-default-features",
            )
        else:
            add_check(
                "host_tool_independent_usability",
                "failed",
                f"default features {default_feats} no longer include self_update",
            )
            violations.append(
                {
                    "kind": "host_default_feature_regression",
                    "detail": f"default features {default_feats} missing self_update",
                    "chains": [],
                }
            )

    passed_count = sum(1 for c in checks if c["status"] == "passed")
    failed_count = sum(1 for c in checks if c["status"] == "failed")
    unrun_count = sum(1 for c in checks if c["status"] == "unrun")
    blocked_upstream_count = sum(1 for c in checks if c["status"] == "blocked_upstream")

    return {
        "schema": SCHEMA,
        "status": "passed" if not violations else "failed",
        "provenance": {
            "origin": graph.origin,
            "revision": revision,
            "target": target,
            "profile": profile,
            "cargo_feature_flags": PROFILE_CARGO_FLAGS.get(profile, []),
            "command": command,
            "active_normal_packages": len(graph.normal_active),
            "active_build_packages": len(graph.build_active),
        },
        "counts": {
            "passed": passed_count,
            "failed": failed_count,
            "unrun": unrun_count,
            "blocked_upstream": blocked_upstream_count,
        },
        "storage_closure": {
            "uniform": fsqlite_ok,
            "versions": fsqlite_versions,
            "sources": fsqlite_sources,
            "package_count": len(fsqlite_nodes),
            "packages": [n.to_dict() for n in fsqlite_nodes],
        },
        "runtime_closure": {
            "single_asupersync_line": runtime_line_ok,
            "asupersync_packages": [n.to_dict() for n in asupersync_nodes],
            "asupersync_consumers": asupersync_consumers,
            "competing_runtimes_normal": [n.to_dict() for n in competing_normal],
        },
        "raptorq_closure": {
            "single_codec_source": codec_ok,
            "sources": raptorq_sources,
        },
        "ucr42_bounded_stack": ucr42_report,
        "host_usability": host_usability,
        "checks": checks,
        "violations": violations,
        "open_gaps": open_gaps,
    }


def mutate_lock_add_transitive_runtime(
    lock_data: dict[str, Any],
    *,
    anchor_pkg: str = "fsqlite-wal",
    helper_name: str = "ucr19-transitive-runtime-probe",
    extra_version: str = "0.7.0",
    extra_source: str = CRATES_IO_SOURCE,
) -> dict[str, Any]:
    """Return a deep-copied Cargo.lock with a transitive second `asupersync` runtime."""
    mutated = copy.deepcopy(lock_data)
    packages = mutated["package"]

    # Record the existing asupersync entry so we can disambiguate existing bare
    # `"asupersync"` dependency specs the same way Cargo does when two entries
    # share a crate name.
    orig_asup = [p for p in packages if p["name"] == "asupersync"]
    if len(orig_asup) != 1:
        raise ValueError(
            f"expected exactly 1 original asupersync entry, found {len(orig_asup)}"
        )
    orig_ver = orig_asup[0]["version"]
    orig_src = orig_asup[0].get("source") or CRATES_IO_SOURCE
    disambiguate_source = orig_ver == extra_version
    orig_dep_spec = (
        f"asupersync {orig_ver} ({orig_src})"
        if disambiguate_source
        else f"asupersync {orig_ver}"
    )

    anchored = False
    for pkg in packages:
        deps = pkg.get("dependencies")
        if deps:
            pkg["dependencies"] = [
                orig_dep_spec if d == "asupersync" or d == f"asupersync {orig_ver}" else d
                for d in deps
            ]
        if pkg["name"] == anchor_pkg:
            new_deps = list(pkg.get("dependencies", []))
            new_deps.append(f"{helper_name} 0.1.0")
            pkg["dependencies"] = new_deps
            anchored = True
    if not anchored:
        raise ValueError(f"anchor package '{anchor_pkg}' not found in Cargo.lock")

    extra_dep_spec = (
        f"asupersync {extra_version} ({extra_source})"
        if disambiguate_source or extra_source != CRATES_IO_SOURCE
        else f"asupersync {extra_version}"
    )
    packages.append(
        {
            "name": helper_name,
            "version": "0.1.0",
            "source": CRATES_IO_SOURCE,
            "dependencies": [extra_dep_spec],
        }
    )
    packages.append(
        {
            "name": "asupersync",
            "version": extra_version,
            "source": extra_source,
            "checksum": "0" * 64,
        }
    )
    return mutated


def mutate_lock_add_transitive_codec(
    lock_data: dict[str, Any],
    *,
    anchor_pkg: str = "fsqlite-wal",
    helper_name: str = "ucr19-transitive-codec-probe",
    codec_name: str = "raptorq",
    codec_version: str = "2.0.0",
    codec_source: str = CRATES_IO_SOURCE,
) -> dict[str, Any]:
    """Return a deep-copied Cargo.lock with a transitive second RaptorQ codec crate."""
    mutated = copy.deepcopy(lock_data)
    packages = mutated["package"]
    anchored = False
    for pkg in packages:
        if pkg["name"] == anchor_pkg:
            deps = list(pkg.get("dependencies", []))
            deps.append(f"{helper_name} 0.1.0")
            pkg["dependencies"] = deps
            anchored = True
            break
    if not anchored:
        raise ValueError(f"anchor package '{anchor_pkg}' not found in Cargo.lock")

    packages.append(
        {
            "name": helper_name,
            "version": "0.1.0",
            "source": CRATES_IO_SOURCE,
            "dependencies": [f"{codec_name} {codec_version}"],
        }
    )
    packages.append(
        {
            "name": codec_name,
            "version": codec_version,
            "source": codec_source,
            "checksum": "1" * 64,
        }
    )
    return mutated


def verify_lock_with_mutations(
    lock_data: dict[str, Any],
    *,
    profile: str = "bundled",
    manifest_data: dict[str, Any] | None = None,
    target: str | None = None,
    expected_asupersync_version: str | None = None,
    require_ucr42: bool = False,
    revision: str | None = None,
    command: str | None = None,
) -> dict[str, Any]:
    """Compare clean lock against two independent transitive runtime & codec mutations."""
    clean_graph = build_graph_from_lock(
        lock_data, profile=profile, manifest_data=manifest_data
    )
    clean_report = qualify_graph(
        clean_graph,
        profile=profile,
        target=target,
        expected_asupersync_version=expected_asupersync_version,
        require_ucr42=require_ucr42,
        manifest_data=manifest_data,
        revision=revision,
        command=command,
    )

    mut_runtime_lock = mutate_lock_add_transitive_runtime(lock_data)
    mut_runtime_graph = build_graph_from_lock(
        mut_runtime_lock, profile=profile, manifest_data=manifest_data
    )
    mut_runtime_report = qualify_graph(
        mut_runtime_graph,
        profile=profile,
        target=target,
        expected_asupersync_version=expected_asupersync_version,
        require_ucr42=require_ucr42,
        manifest_data=manifest_data,
        revision=revision,
        command=command,
    )
    runtime_chains = [
        ch
        for v in mut_runtime_report["violations"]
        if v["kind"] == "mixed_runtime_line"
        for ch in v.get("chains", [])
        if "ucr19-transitive-runtime-probe" in ch
    ]
    mut_runtime_caught = (
        mut_runtime_report["status"] == "failed" and len(runtime_chains) > 0
    )

    mut_codec_lock = mutate_lock_add_transitive_codec(lock_data)
    mut_codec_graph = build_graph_from_lock(
        mut_codec_lock, profile=profile, manifest_data=manifest_data
    )
    mut_codec_report = qualify_graph(
        mut_codec_graph,
        profile=profile,
        target=target,
        expected_asupersync_version=expected_asupersync_version,
        require_ucr42=require_ucr42,
        manifest_data=manifest_data,
        revision=revision,
        command=command,
    )
    codec_chains = [
        ch
        for v in mut_codec_report["violations"]
        if v["kind"] == "mixed_codec_source"
        for ch in v.get("chains", [])
        if "ucr19-transitive-codec-probe" in ch and "raptorq 2.0.0" in ch
    ]
    mut_codec_caught = mut_codec_report["status"] == "failed" and len(codec_chains) > 0

    all_ok = clean_report["status"] == "passed" and mut_runtime_caught and mut_codec_caught
    passed = clean_report["counts"]["passed"] + int(mut_runtime_caught) + int(mut_codec_caught)
    failed = (
        clean_report["counts"]["failed"]
        + int(not mut_runtime_caught)
        + int(not mut_codec_caught)
    )
    unrun = clean_report["counts"]["unrun"]
    blocked_upstream = clean_report["counts"].get("blocked_upstream", 0)

    return {
        "schema": SCHEMA,
        "status": "passed" if all_ok else "failed",
        "counts": {
            "passed": passed,
            "failed": failed,
            "unrun": unrun,
            "blocked_upstream": blocked_upstream,
        },
        "clean": clean_report,
        "mutations": {
            "transitive_second_runtime": {
                "expected": "failed",
                "observed": mut_runtime_report["status"],
                "detected": mut_runtime_caught,
                "transitive_chains": runtime_chains,
                "violations": mut_runtime_report["violations"],
            },
            "transitive_second_codec": {
                "expected": "failed",
                "observed": mut_codec_report["status"],
                "detected": mut_codec_caught,
                "transitive_chains": codec_chains,
                "violations": mut_codec_report["violations"],
            },
        },
    }


def _detect_git_revision(repo: Path) -> str | None:
    try:
        out = subprocess.check_output(
            ["git", "-C", str(repo), "rev-parse", "HEAD"],
            stderr=subprocess.DEVNULL,
            text=True,
            timeout=5,
        )
        return out.strip() or None
    except (OSError, subprocess.SubprocessError):
        return None


def _run_cargo_metadata(
    repo: Path, *, profile: str, target: str | None
) -> tuple[dict[str, Any], str]:
    cmd = ["cargo", "metadata", "--locked", "--format-version", "1"]
    if target:
        cmd.extend(["--filter-platform", target])
    cmd.extend(PROFILE_CARGO_FLAGS[profile])
    raw = subprocess.check_output(cmd, cwd=str(repo), text=True, timeout=120)
    return json.loads(raw), " ".join(cmd)


def _print_human_summary(report: dict[str, Any]) -> None:
    if "clean" in report and "mutations" in report:
        clean = report["clean"]
        _print_human_summary(clean)
        print("\n=== Mutation Comparison ===")
        for mname, mdata in report["mutations"].items():
            print(
                f"  [{('CAUGHT' if mdata['detected'] else 'MISSED')}] {mname}: "
                f"expected={mdata['expected']} observed={mdata['observed']}"
            )
            for ch in mdata["transitive_chains"]:
                print(f"    chain: {ch}")
        c = report["counts"]
        print(
            f"\nCombined counts: passed={c['passed']} failed={c['failed']} "
            f"unrun={c['unrun']} blocked_upstream={c.get('blocked_upstream', 0)} "
            f"status={report['status']}"
        )
        return

    prov = report["provenance"]
    print(f"UCR-19 Closure Qualification ({prov['profile']}, origin={prov['origin']})")
    if prov.get("revision"):
        print(f"  revision: {prov['revision']}")
    if prov.get("target"):
        print(f"  target:   {prov['target']}")
    print(f"  features: {prov['cargo_feature_flags']}")
    print(
        f"  active:   normal={prov['active_normal_packages']} build={prov['active_build_packages']}"
    )
    sc = report["storage_closure"]
    print(
        f"  storage:  uniform={sc['uniform']} count={sc['package_count']} "
        f"versions={sc['versions']} sources={sc['sources']}"
    )
    rc = report["runtime_closure"]
    asup = [
        f"{p['name']} {p['version']} ({p['source']}) features={p['features']}"
        for p in rc["asupersync_packages"]
    ]
    print(f"  runtime:  single_line={rc['single_asupersync_line']} asupersync={asup}")
    print(
        f"  raptorq:  single_source={report['raptorq_closure']['single_codec_source']} "
        f"providers={[s['provider'] for s in report['raptorq_closure']['sources']]}"
    )
    u42 = report["ucr42_bounded_stack"]
    print(
        f"  ucr-42:   status={u42['status']} required={u42['required']} "
        f"cc_via_stacker_or_psm={u42['cc_build_path_via_stacker_or_psm']}"
    )
    for ch in u42.get("chains", []):
        print(f"    ucr-42 chain: {ch}")
    for check in report["checks"]:
        print(f"  [{check['status'].upper():16s}] {check['name']}: {check['detail']}")
        for ch in check.get("chains", []):
            print(f"    chain: {ch}")
    if report["open_gaps"]:
        print("  Open upstream gaps:")
        for gap in report["open_gaps"]:
            print(f"    - {gap['id']} ({gap['upstream']}): {gap['detail']}")
    c = report["counts"]
    print(
        f"  Counts: passed={c['passed']} failed={c['failed']} unrun={c['unrun']} "
        f"blocked_upstream={c.get('blocked_upstream', 0)} status={report['status']}"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Qualify beads_rust bundled storage, runtime, and RaptorQ closure (UCR-19)."
    )
    default_repo = Path(__file__).resolve().parents[1]
    parser.add_argument("--repo", type=Path, default=default_repo)
    parser.add_argument("--lockfile", type=Path, default=None)
    parser.add_argument("--manifest", type=Path, default=None)
    parser.add_argument(
        "--metadata",
        type=Path,
        default=None,
        help="Path to pre-generated `cargo metadata --locked --format-version 1` JSON.",
    )
    parser.add_argument(
        "--run-cargo-metadata",
        action="store_true",
        help="Invoke `cargo metadata --locked --format-version 1` read-only for the chosen profile.",
    )
    parser.add_argument(
        "--profile",
        choices=sorted(PROFILE_CARGO_FLAGS),
        default="bundled",
        help="Feature profile to qualify (default: bundled = --no-default-features).",
    )
    parser.add_argument("--target", default=None, help="Target triple for --filter-platform.")
    parser.add_argument(
        "--expected-asupersync-version",
        default=None,
        help="Optional exact asupersync version required by GOV.03.",
    )
    parser.add_argument(
        "--require-ucr42",
        action="store_true",
        help="Fail closed (exit 1) if fsqlite* still pulls stacker/psm (UCR-42).",
    )
    parser.add_argument(
        "--verify-mutations",
        action="store_true",
        help="Compare clean Cargo.lock against transitive runtime & codec mutations.",
    )
    parser.add_argument("--json", action="store_true", help="Emit JSON output.")
    args = parser.parse_args(argv)

    repo = args.repo.resolve()
    lock_path = (args.lockfile or (repo / "Cargo.lock")).resolve()
    manifest_path = (args.manifest or (repo / "Cargo.toml")).resolve()

    try:
        lock_data = tomllib.loads(lock_path.read_text(encoding="utf-8"))
        manifest_data = (
            tomllib.loads(manifest_path.read_text(encoding="utf-8"))
            if manifest_path.is_file()
            else None
        )
    except (OSError, tomllib.TOMLDecodeError) as exc:
        print(f"error reading manifest/lockfile: {exc}", file=sys.stderr)
        return 2

    revision = _detect_git_revision(repo)
    invoked_cmd = " ".join(sys.argv)

    if args.verify_mutations:
        report = verify_lock_with_mutations(
            lock_data,
            profile=args.profile,
            manifest_data=manifest_data,
            target=args.target,
            expected_asupersync_version=args.expected_asupersync_version,
            require_ucr42=args.require_ucr42,
            revision=revision,
            command=invoked_cmd,
        )
    elif args.metadata is not None or args.run_cargo_metadata:
        try:
            if args.metadata is not None:
                meta = json.loads(args.metadata.read_text(encoding="utf-8"))
                cmd_str = f"metadata:{args.metadata}"
            else:
                meta, cmd_str = _run_cargo_metadata(
                    repo, profile=args.profile, target=args.target
                )
            graph = build_graph_from_metadata(meta, lock_data=lock_data)
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            print(f"error loading cargo metadata: {exc}", file=sys.stderr)
            return 2
        report = qualify_graph(
            graph,
            profile=args.profile,
            target=args.target,
            expected_asupersync_version=args.expected_asupersync_version,
            require_ucr42=args.require_ucr42,
            manifest_data=manifest_data,
            revision=revision,
            command=cmd_str,
        )
    else:
        try:
            graph = build_graph_from_lock(
                lock_data, profile=args.profile, manifest_data=manifest_data
            )
        except ValueError as exc:
            print(f"error parsing lock graph: {exc}", file=sys.stderr)
            return 2
        report = qualify_graph(
            graph,
            profile=args.profile,
            target=args.target,
            expected_asupersync_version=args.expected_asupersync_version,
            require_ucr42=args.require_ucr42,
            manifest_data=manifest_data,
            revision=revision,
            command=invoked_cmd,
        )

    if args.json:
        print(json.dumps(report, indent=2))
    else:
        _print_human_summary(report)

    return 0 if report["status"] == "passed" else 1


if __name__ == "__main__":
    raise SystemExit(main())
