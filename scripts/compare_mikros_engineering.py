#!/usr/bin/env python3
"""Compare matched before/after single_instance measurements without running code.

Use --before/--after for one pair, or repeat --pair LABEL,BEFORE_JSON,AFTER_JSON.
Cost ratios are before / after: a time ratio above one is an observed speedup.
"""

import argparse
import json
import math
from pathlib import Path
from statistics import median
import sys

from compare_local_reproduction import memory_diagnostics, read_json, require, sha256


ROOT = Path(__file__).resolve().parents[1]
MATCHED_DOCUMENT = ("log_n", "threads", "instances", "seed", "circuit", "mikros_protocol",
                    "circuit_geometry", "reps", "warmups", "cpu_affinity")
MATCHED_METADATA = (
    "system", "threads", "all_core_threads", "instances", "mode", "seed", "log_gates",
    "repetitions", "warmups", "circuit_layout", "genuine_gate_count", "gates_per_instance",
    "total_gates", "private_input_bits", "private_input_values", "plonk_domain_size", "copy_domain_size",
    "r1cs_rows", "r1cs_matrix_log", "r1cs_outer_blocks", "arithmetization", "matrix_authentication",
    "public_io", "fixture_digest", "comparison_fixture_digest", "matrix_digest", "witness_digest",
    "pcs_backend", "pcs_profile", "pcs_packed_direct", "witness_pcs_parameters", "public_pcs_parameters",
    "witness_words", "public_words", "baseline_skip", "copy_mode", "copy_field_bits", "copy_kappa",
    "tag_bits", "copy_grinding_enabled", "piop_grinding", "value_bits", "target_features",
)
LABELS = {"mikros": "Mikros packed", "flock": "FLOCK", "mikros-direct-f128": "Mikros direct F128"}
METRIC_LABELS = {
    "prover_ms": "完整 prover (ms)", "verifier_ms": "完整 verifier (ms)",
    "copy_prepare_ms": "Online copy preparation (ms)", "copy_ms": "Permutation PIOP (ms)",
    "online_permutation_ms": "Online permutation 无 PCS (ms)", "gate_ms": "Gate prover (ms)",
    "copy_verifier_ms": "Copy verifier (ms)", "gate_verifier_ms": "Gate verifier (ms)",
    "peak_rss_gib": "整个进程 peak RSS (GiB)", "peak_memory_footprint_gib": "BSD peak footprint (GiB)",
}


def matching_fields(before, after, keys, context, required=False):
    checked = []
    for key in keys:
        if required or key in before or key in after:
            require(key in before and key in after, f"{context}: missing matching field {key}")
            require(before[key] == after[key], f"{context}: {key} differs: {before[key]!r} vs {after[key]!r}")
            checked.append(key)
    return checked


def protocol_receipts(value, prefix=""):
    """Collect all source/proof receipts and proof sizes present in a sample."""
    result = {}
    if isinstance(value, dict):
        for key, child in value.items():
            path = f"{prefix}.{key}" if prefix else key
            if key.endswith(("_blake3", "_sha256", "_digest", "_proof_bytes")) or key in ("proof_bytes", "source_receipt", "receipt"):
                result[path] = child
            else:
                result.update(protocol_receipts(child, path))
    return result


def cost_comparison(before, after):
    require(all(type(value) in (int, float) and math.isfinite(value) and value >= 0
                for value in (before, after)), "invalid cost metric")
    return {"before": before, "after": after, "ratio_before_over_after": before / after if after else None,
            "delta_after_minus_before": after - before,
            "percent_change": (after / before - 1) * 100 if before else None}


def sample_costs(row):
    times, verifier = row["times"], row.get("verifier_times", {})
    costs = {"prover_ms": times["prover_ms"], "verifier_ms": row["verify_ms"]}
    for key in ("copy_prepare_ms", "copy_ms"):
        if key in times:
            costs[key] = times[key]
    if "copy_prepare_ms" in times and "copy_ms" in times:
        costs["online_permutation_ms"] = times["copy_prepare_ms"] + times["copy_ms"]
    if "gates_ms" in times:
        costs["gate_ms"] = times["gates_ms"]
    if "copy_ms" in verifier:
        costs["copy_verifier_ms"] = verifier["copy_ms"]
    for key in ("gate_ms", "gates_ms"):
        if key in verifier:
            costs["gate_verifier_ms"] = verifier[key]
    return costs


def reports(doc):
    result = {report["metadata"]["system"]: report for report in doc["reports"]}
    if doc.get("direct_f128"):
        result["mikros-direct-f128"] = doc["direct_f128"]
    return result


def memory_info(doc):
    folder = Path(doc["raw_directory"])
    folder = folder if folder.is_absolute() else ROOT / folder
    if all((folder / f"{worker}.{stream}.txt").is_file()
           for worker in ("mikros", "flock", "mikros-direct-f128") for stream in ("stdout", "stderr")):
        return memory_diagnostics(doc)
    return {"available": False, "reason": "Raw stderr/stdout sidecars unavailable; JSON RSS remains usable", "workers": {}}


def compare_pair(label, before_path, after_path):
    before, after = read_json(before_path), read_json(after_path)
    fields = matching_fields(before, after, MATCHED_DOCUMENT, label, required=True)
    for key in ("build_profile_expected", "build_rustflags_expected"):
        matching_fields(before, after, (key,), label)
    matching_fields(before.get("host", {}), after.get("host", {}), ("system", "release", "machine"), label)
    for key in ("machdep.cpu.brand_string", "hw.memsize", "hw.model"):
        old = before.get("host", {}).get("cpu_memory", {}).get(key, {})
        new = after.get("host", {}).get("cpu_memory", {}).get(key, {})
        if old.get("returncode") == new.get("returncode") == 0:
            require(old["stdout"].strip() == new["stdout"].strip(), f"{label}: host {key} changed")
    before_reports, after_reports = reports(before), reports(after)
    require(before_reports.keys() == after_reports.keys(), f"{label}: worker sets differ")
    before_memory, after_memory = memory_info(before), memory_info(after)
    workers = {}
    for worker, old in before_reports.items():
        new = after_reports[worker]
        metadata_fields = matching_fields(old["metadata"], new["metadata"], MATCHED_METADATA, f"{label}/{worker}")
        matching_fields(old, new, ("comparison_statement",), f"{label}/{worker}")
        def index_samples(report):
            indexed = {}
            for row in report["samples"]:
                key = (row["warmup"], row["repetition"])
                require(key not in indexed, f"{label}/{worker}: duplicate sample {key}")
                require(row["verified"] is True and row["transcript_match"] is True,
                        f"{label}/{worker}: proof validation failed")
                for flag in ("pcs_config_match", "pcs_complete"):
                    require(flag not in row or row[flag] is True, f"{label}/{worker}: {flag} failed")
                indexed[key] = row
            return indexed
        old_samples, new_samples = index_samples(old), index_samples(new)
        require(old_samples.keys() == new_samples.keys(), f"{label}/{worker}: repetitions differ")
        pairs = []
        for key, old_row in old_samples.items():
            new_row = new_samples[key]
            old_receipts, new_receipts = protocol_receipts(old_row), protocol_receipts(new_row)
            require(old_receipts == new_receipts, f"{label}/{worker}/{key}: proof/source hash or proof size differs: "
                    + ", ".join(path for path in old_receipts.keys() | new_receipts.keys()
                                if old_receipts.get(path) != new_receipts.get(path)))
            old_cost, new_cost = sample_costs(old_row), sample_costs(new_row)
            require(old_cost.keys() == new_cost.keys(), f"{label}/{worker}: phase metric sets differ")
            pairs.append({"warmup": key[0], "repetition": key[1], "matching_receipts": old_receipts,
                          "costs": {metric: cost_comparison(value, new_cost[metric]) for metric, value in old_cost.items()}})
        measured = [pair for pair in pairs if pair["warmup"] is False]
        require(measured, f"{label}/{worker}: no measured proofs")
        metrics = {metric: cost_comparison(median(pair["costs"][metric]["before"] for pair in measured),
                                           median(pair["costs"][metric]["after"] for pair in measured))
                   for metric in measured[0]["costs"]}
        metrics["peak_rss_gib"] = cost_comparison(old["peak_rss_kib"] / 2**20, new["peak_rss_kib"] / 2**20)
        old_mem = before_memory.get("workers", {}).get(worker, {})
        new_mem = after_memory.get("workers", {}).get(worker, {})
        if old_mem.get("peak_memory_footprint_bytes") is not None and new_mem.get("peak_memory_footprint_bytes") is not None:
            metrics["peak_memory_footprint_gib"] = cost_comparison(old_mem["peak_memory_footprint_bytes"] / 2**30,
                                                                  new_mem["peak_memory_footprint_bytes"] / 2**30)
        workers[worker] = {"matching_metadata_fields": metadata_fields, "all_proof_and_source_receipts_match": True,
                           "measured_pairs": len(measured), "sample_pairs": pairs, "metrics": metrics,
                           "memory": {"before": old_mem, "after": new_mem}}
    return {"label": label, "log_n": before["log_n"], "threads": before["threads"], "seed": before["seed"],
            "reps": before["reps"], "warmups": before["warmups"], "matching_document_fields": fields,
            "inputs": {"before": {"path": str(before_path), "sha256": sha256(before_path),
                                    "worker_sha256": before.get("worker_sha256"), "git_commit": before.get("git_commit")},
                       "after": {"path": str(after_path), "sha256": sha256(after_path),
                                   "worker_sha256": after.get("worker_sha256"), "git_commit": after.get("git_commit")}},
            "workers": workers}


def render(doc):
    lines = ["# Mikros 工程优化：匹配的前后对照", "",
             "成本倍率统一为 **before / after**；时间倍率大于 1 表示本次 after 更快。"
             "每个 repetition 单独配对，排除 warmup 后按各侧中位数计算倍率。", "",
             "报告先校验线程数、seed、规模、几何、PCS 参数和电路声明一致，再逐样本校验所有可用 proof/source hash 与 proof bytes。"
             "worker 二进制 hash 可以不同；协议证明与源收据必须一致，否则停止生成对照。", ""]
    for pair in doc["pairs"]:
        lines += [f"## {pair['label']}：N=2^{pair['log_n']}", "",
                  f"单线程设置：{pair['threads']} worker thread(s)；seed={pair['seed']}；"
                  f"每侧 {pair['reps']} 次测量、{pair['warmups']} 次预热。所有配对 proof/source 收据一致。", "",
                  "| Worker | 指标 | Before | After | Before / after | After 变化 |",
                  "|:---|:---|---:|---:|---:|---:|"]
        for worker, result in pair["workers"].items():
            for metric, values in result["metrics"].items():
                ratio = f"{values['ratio_before_over_after']:.3f}×" if values["ratio_before_over_after"] is not None else "—"
                percent = f"{values['percent_change']:+.2f}%" if values["percent_change"] is not None else "—"
                lines.append(f"| {LABELS.get(worker, worker)} | {METRIC_LABELS[metric]} | {values['before']:,.3f} | "
                             f"{values['after']:,.3f} | {ratio} | {percent} |")
        lines += ["", "| Worker | Before 系统 swap in / out (GiB) | After 系统 swap in / out (GiB) | Before → after 系统 swap used 增量 (MiB) |",
                  "|:---|---:|---:|---:|"]
        for worker, result in pair["workers"].items():
            def swap(side):
                values = result["memory"][side].get("system_wide_swap_bytes", {})
                return " / ".join(f"{values[key] / 2**30:+.3f}" if key in values else "未记录" for key in ("Swapins", "Swapouts"))
            def used(side):
                value = result["memory"][side].get("system_wide_swap_used_delta_mib")
                return f"{value:+,.2f}" if value is not None else "未记录"
            lines.append(f"| {LABELS.get(worker, worker)} | {swap('before')} | {swap('after')} | {used('before')} → {used('after')} |")
        lines += ["", f"输入：[before]({pair['inputs']['before']['path']}) / [after]({pair['inputs']['after']['path']})。", ""]
    lines += ["## 解释限制", "",
              "- 一次冷样本不能描述方差。优先使用新鲜、相同配置的 before/after；旧原始 N=2²⁵ 运行只能作为历史参考。"
              "FLOCK 与 direct 对照也可能随系统负载、温度和内存状态波动，应结合相邻采样窗口判断。",
              "- vm_stat 与 vm.swapusage 为全系统快照，增量不能全部归因于某个 worker，"
              "也无法精确定位哪个在线阶段换页。低 RSS 不能解释成更低的总内存需求；"
              "BSD peak footprint 为独立指标，压缩、换页和内存压力会影响耗时与 resident set。",
              "- Online permutation 为 copy preparation + permutation PIOP，包含 terminal evaluation，排除 PCS 与 joint opening reduction。"
              "各阶段中位数与完整 prover 中位数是不同统计量，不要求相加相等。",
              "- 已否决的 field TBL 批转换候选在微基准约慢 2.1 倍，未作为默认实现；"
              "PMULL 原语微基准约 69 倍的局部差距不能当作端到端收益。工程收益以上述匹配 E2E 与阶段实测为准。",
              "- 冻结的论文源码未修改。生产实现保留 Scalar/Lookup 参考和既有 x86 路径；"
              "ARM 优化必须保持相同协议、挑战、source claims 与序列化 proof bytes。", ""]
    return "\n".join(lines)


def parse_options():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--pair", action="append", default=[], metavar="LABEL,BEFORE,AFTER")
    parser.add_argument("--before", type=Path)
    parser.add_argument("--after", type=Path)
    parser.add_argument("--label", default="Matched before/after")
    parser.add_argument("--output", required=True, type=Path, help="Markdown path; matching .json is also written")
    options = parser.parse_args()
    if bool(options.before) != bool(options.after):
        parser.error("--before and --after must be supplied together")
    pairs = []
    if options.before:
        pairs.append((options.label, options.before.resolve(), options.after.resolve()))
    for value in options.pair:
        parts = value.split(",", 2)
        if len(parts) != 3 or not all(parts):
            parser.error("--pair must be LABEL,BEFORE_JSON,AFTER_JSON")
        pairs.append((parts[0], Path(parts[1]).resolve(), Path(parts[2]).resolve()))
    if not pairs:
        parser.error("supply --before/--after or at least one --pair")
    return options, pairs


def main():
    options, pairs = parse_options()
    doc = {"schema_version": 1, "cost_ratio_definition": "before/after; times >1 mean faster after",
           "pairs": [compare_pair(label, before, after) for label, before, after in pairs],
           "rejected_candidates": {"field_tbl_batch_conversion": "approximately 2.1x slower; not enabled"},
           "primitive_speedup_caveat": "approximately 69x PMULL primitive result is not an E2E speedup"}
    output = options.output.resolve().with_suffix(".md")
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(render(doc), encoding="utf-8")
    output.with_suffix(".json").write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    print(f"Saved {output}")
    print(f"Saved {output.with_suffix('.json')}")


if __name__ == "__main__":
    try:
        main()
    except (ValueError, KeyError, TypeError, OSError) as error:
        print(f"Engineering comparison failed: {error}", file=sys.stderr)
        sys.exit(1)
